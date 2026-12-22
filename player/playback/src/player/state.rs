//! State shared by the player's threads.

use super::clock::Clock;
use super::queue::{History, Queue};
use super::subs::Store;
use super::{Cue, Event, Listener, Options, Phase, SeekMode, Snapshot, Stats};
use crate::platform::{AudioDecoder, AudioFormat, Platform};
use shared::bytes::{Halt, Source};
use shared::error::Error;
use shared::media::{Kind, Track, TrackId};
use shared::time::Us;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Messages to the control thread: commands from the app and reports from the other threads.
pub(super) enum Msg {
    Play(bool),
    Seek(Us, SeekMode),
    /// A preview frame while the app drags through the film.
    Scrub(Us),
    /// A skip by this much from where the film is.
    Skip(Us),
    /// The drag ended here: play on from it.
    CommitScrub(Us, SeekMode),
    /// Where a drag shown by the app's own thumbnails rests: a hint for the source to fetch
    /// ahead, which moves nothing here.
    ScrubHint(Us),
    Audio(TrackId),
    Subtitle(Option<TrackId>),
    Stop,
    /// The first frame at or after the target is decoded (and shown).
    VideoReady {
        gen: u64,
        pts: Us,
    },
    /// Audio for the target is written and waiting.
    AudioReady {
        gen: u64,
    },
    /// A lane has played out the end of the file.
    LaneEnded {
        kind: Kind,
        gen: u64,
    },
    /// Frames stopped coming out of the video decoder while it had input.
    VideoStall {
        gen: u64,
    },
    /// The server had to wait for missing bytes at this generation's seek.
    SeekCacheMiss {
        gen: u64,
    },
    LoaderEnded {
        gen: u64,
    },
    /// The loader can't go on (the file is gone, or broken here): what is loaded still plays.
    LoaderError {
        gen: u64,
        error: Error,
    },
    /// The network failed under the loader: it keeps trying, picking up where it stopped.
    LoaderTrouble {
        gen: u64,
        error: Error,
    },
    /// The loader is reading again after trouble.
    LoaderOk {
        gen: u64,
    },
    /// A lane replaced a decoder that failed: the pipeline restarts from where it is.
    Repaired {
        kind: Kind,
        gen: u64,
    },
    /// A lane can't go on (in generation `gen`): no decoder, the output refused, no way to play.
    LaneError {
        kind: Kind,
        gen: u64,
        error: Error,
    },
    /// A lane's thread panicked: it is gone for good.
    LaneCrashed {
        kind: Kind,
        error: Error,
    },
    /// The loader thread panicked.
    LoaderCrashed(Error),
    /// The source couldn't re-read the new sound alone for a sound switch: control switches
    /// with a seek instead.
    RereadFailed {
        gen: u64,
    },
}

/// How the current audio track reaches the speakers.
pub(super) enum AudioPath {
    Passthrough {
        format: AudioFormat,
        label: String,
    },
    Decode {
        decoder: Box<dyn AudioDecoder>,
        /// Packet transforms before the decoder (PCM the decoder can't take as it is).
        filters: Vec<Box<dyn shared::codec::Filter>>,
        label: String,
        /// What the decoder was made for: a failed one is replaced with another of the same.
        cfg: Box<shared::codec::DecoderConfig>,
    },
}

/// The sound control wants next: the audio lane builds its way to the speakers itself, after
/// letting go of the old one (TVs often allow one audio decoder at a time).
pub(super) struct AudioWant {
    pub track: Track,
    /// Sending it to the TV compressed is allowed (not when the TV turned that down).
    pub passthrough: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SeekTarget {
    pub gen: u64,
    pub to: Us,
    pub mode: SeekMode,
    /// Set by the loader once it knows: the keyframe the file will be read from.
    pub keyframe: Option<Us>,
}

pub(super) struct Core {
    pub platform: Arc<dyn Platform>,
    listener: Arc<dyn Listener>,
    pub opts: Options,
    tx: Mutex<Sender<Msg>>,
    pub clock: Clock,
    pub gen: AtomicU64,
    seek: Mutex<SeekTarget>,
    pub video: Queue,
    pub audio: Queue,
    pub subs: Queue,
    pub stop: AtomicBool,
    /// Cuts off every network request of the film and its subtitle files (`opts.http.halt`).
    halt: Arc<Halt>,
    /// Who may hold decoders (they draw on the app's surface), and whether new ones are still
    /// allowed. Closing waits only for these, not for network threads, so it is quick.
    hw: Mutex<Hw>,
    hw_cv: Condvar,
    /// The audio lane sends compressed sound to the TV (rather than decoding it).
    pub audio_passthrough: AtomicBool,
    /// The video lane makes a new decoder at its next restart, instead of flushing the old one.
    pub replace_video: AtomicBool,
    /// Control's word to the audio lane: the output should be playing.
    pub audio_run: AtomicBool,
    /// The app is dragging through the film: only preview pictures move, and the audio lane
    /// holds still (paused once, flushed once when the drag ends) instead of following
    /// every preview's generation.
    pub scrubbing: AtomicBool,
    pub volume: Mutex<f32>,
    /// The sound for the audio lane to pick up at the next generation, or at the next sound
    /// switch.
    pub audio_next: Mutex<Option<AudioWant>>,
    /// Bumped for a sound switch within the generation (the picture plays on): the audio
    /// lane lets go of what it holds, builds `audio_next` and joins the running clock.
    pub audio_switch: AtomicU64,
    pub stats: Mutex<Stats>,
    pub phase: Mutex<Option<Phase>>,
    pub playing: AtomicBool,
    pub duration: Mutex<Option<Us>>,
    /// A seek the app asked for that the control thread hasn't taken yet: the position until then,
    /// so the app never sees the old time flash back after asking for a new one.
    pub asked: Mutex<Option<Us>>,
    pub cues: Mutex<Store>,
    pub source: Mutex<Option<Source>>,
    /// This attempt's diagnostics: every event passes through it.
    pub diag: super::report::Log,
}

impl Core {
    /// `halt` cuts off the film's network requests when the player closes: a new one, or
    /// the one a `HeadStart` opened the film under.
    pub fn new(
        uri: &str,
        attempt: Option<String>,
        platform: Arc<dyn Platform>,
        listener: Arc<dyn Listener>,
        mut opts: Options,
        tx: Sender<Msg>,
        halt: Arc<Halt>,
    ) -> Core {
        opts.fit_uri(uri);
        opts.http.halt = Some(halt.clone());
        let attempt = attempt
            .or_else(|| opts.http.attempt.clone())
            .unwrap_or_else(super::report::new_id);
        opts.http.attempt = Some(attempt.clone());
        let video = Queue::new(History {
            time: opts.history,
            bytes: opts.history_bytes,
        });
        let bitmaps = opts.subtitle_bitmap_bytes;
        let audio = Queue::new(History {
            time: opts.history,
            bytes: opts.audio_history_bytes,
        });
        // The subtitle lane takes packets as soon as they load, so its history must also span
        // the read-ahead to reach back to now (for switching tracks and skipping back).
        let subs = Queue::new(History {
            time: opts.history + opts.buffer_ahead,
            bytes: 4 << 20,
        });
        Core {
            platform,
            listener,
            opts,
            tx: Mutex::new(tx),
            clock: Clock::default(),
            gen: AtomicU64::new(0),
            seek: Mutex::new(SeekTarget {
                gen: 0,
                to: Us::ZERO,
                mode: SeekMode::Exact,
                keyframe: None,
            }),
            video,
            audio,
            subs,
            stop: AtomicBool::new(false),
            halt,
            hw: Mutex::new(Hw::default()),
            hw_cv: Condvar::new(),
            audio_passthrough: AtomicBool::new(false),
            replace_video: AtomicBool::new(false),
            audio_run: AtomicBool::new(false),
            scrubbing: AtomicBool::new(false),
            volume: Mutex::new(1.0),
            audio_next: Mutex::new(None),
            audio_switch: AtomicU64::new(0),
            stats: Mutex::new(Stats::default()),
            phase: Mutex::new(Some(Phase::Opening)),
            playing: AtomicBool::new(true),
            duration: Mutex::new(None),
            asked: Mutex::new(None),
            cues: Mutex::new(Store::new(bitmaps)),
            source: Mutex::new(None),
            diag: super::report::Log::with_id(uri, attempt),
        }
    }

    pub fn diag_sample(&self) -> super::report::Sample {
        let now = self.now_ns();
        let duration = *lock(&self.duration);
        let mut position = lock(&self.asked)
            .unwrap_or_else(|| self.clock.now(now))
            .max(Us::ZERO);
        if let Some(d) = duration {
            position = position.min(d);
        }
        let buffered = self
            .video
            .last()
            .into_iter()
            .chain(self.audio.last())
            .min()
            .unwrap_or(position)
            .max(position);
        let st = self.stats();
        super::report::Sample {
            pos_ms: Some(position.ms()),
            buf_ms: Some((buffered - position).ms()),
            buf_bytes: Some((self.video.bytes() + self.audio.bytes() + self.subs.bytes()) as u64),
            frames_shown: Some(st.frames_shown),
            frames_dropped: Some(st.frames_dropped),
            video_stalls: Some(st.video_stalls),
        }
    }

    pub fn send(&self, m: Msg) {
        let _ = lock(&self.tx).send(m);
    }

    pub fn log(&self, line: &str) {
        self.platform.log(line);
    }

    pub fn emit(&self, e: Event) {
        if matches!(
            e,
            Event::Phase(_) | Event::FirstFrame | Event::Network { .. } | Event::Error { .. }
        ) {
            self.diag.event_with(&e, self.diag_sample());
        } else {
            self.diag.event(&e);
        }
        self.listener.event(e);
    }

    pub fn now_ns(&self) -> i64 {
        self.platform.now_ns()
    }

    pub fn gen(&self) -> u64 {
        self.gen.load(Ordering::Acquire)
    }

    /// Claims the right to hold decoders; None once closing has begun. The claim ends when the
    /// token drops, however its thread ends (a panic too), so closing never waits for nothing.
    pub fn take_hw(self: &Arc<Self>) -> Option<HwToken> {
        let mut h = lock(&self.hw);
        if h.closed {
            return None;
        }
        h.holders += 1;
        Some(HwToken(self.clone()))
    }

    /// New decoders are still allowed (closing hasn't begun).
    pub fn hw_open(&self) -> bool {
        !lock(&self.hw).closed
    }

    /// Forbids new decoders and waits (at most `max`) until the existing ones are gone.
    pub fn close_hw(&self, max: Duration) {
        let mut h = lock(&self.hw);
        h.closed = true;
        let deadline = Instant::now() + max;
        while h.holders > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            h = self
                .hw_cv
                .wait_timeout(h, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub fn set_seek(&self, t: SeekTarget) {
        *lock(&self.seek) = t;
    }

    /// The loader found the keyframe for `gen`.
    pub fn set_keyframe(&self, gen: u64, at: Us) {
        let mut s = lock(&self.seek);
        if s.gen == gen {
            s.keyframe = Some(at);
        }
    }

    /// Where lanes start keeping output for `gen`: the exact target, or the keyframe. None
    /// until known: a keyframe seek learns its keyframe from the loader, and a lane that asked
    /// early and kept the target instead would throw away everything from the keyframe on.
    pub fn keep_from(&self, gen: u64) -> Option<Us> {
        let s = lock(&self.seek);
        if s.gen != gen {
            return None;
        }
        match s.mode {
            SeekMode::Exact => Some(s.to),
            SeekMode::Keyframe => s.keyframe.map(|k| k.min(s.to)),
        }
    }

    pub fn stats(&self) -> MutexGuard<'_, Stats> {
        lock(&self.stats)
    }

    pub fn set_volume(&self, v: f32) {
        *lock(&self.volume) = v.clamp(0.0, 1.0);
    }

    pub fn snapshot(&self) -> Snapshot {
        let now = self.now_ns();
        let duration = *lock(&self.duration);
        let mut position = lock(&self.asked)
            .unwrap_or_else(|| self.clock.now(now))
            .max(Us::ZERO);
        if let Some(d) = duration {
            position = position.min(d);
        }
        let buffered = self
            .video
            .last()
            .into_iter()
            .chain(self.audio.last())
            .min()
            .unwrap_or(position)
            .max(position);
        let mut stats = self.stats().clone();
        stats.buffer_bytes = (self.video.bytes() + self.audio.bytes() + self.subs.bytes()) as u64;
        stats.buffer_ahead_ms = (buffered - position).ms();
        if let Some(src) = lock(&self.source).as_ref() {
            let s = src.stats();
            stats.network_rate = s.rate;
            stats.network_bytes = s.bytes_in;
            stats.reconnects = s.reconnects;
        }
        Snapshot {
            phase: *lock(&self.phase),
            playing: self.playing.load(Ordering::Relaxed),
            scrubbing: self.scrubbing.load(Ordering::Relaxed),
            position,
            duration,
            buffered,
            stats,
        }
    }

    /// The loaded packets are at the byte budget: the loader waits for playing to take some.
    pub fn buffer_full(&self) -> bool {
        self.video.bytes() + self.audio.bytes() + self.subs.bytes() >= self.opts.buffer_bytes
    }

    pub fn cues_now(&self) -> Vec<Cue> {
        let t = self.clock.now(self.now_ns());
        lock(&self.cues).at(t)
    }

    /// The control thread panicked: stop everything and tell the app.
    pub fn crashed(&self, e: Error) {
        self.stop.store(true, Ordering::Release);
        self.video.wake();
        self.audio.wake();
        self.subs.wake();
        self.emit(Event::Error {
            kind: e.kind(),
            message: e.to_string(),
        });
        *lock(&self.phase) = Some(Phase::Failed);
        self.emit(Event::Phase(Phase::Failed));
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        // The film's source too, and one still opening.
        self.halt.halt();
        self.video.wake();
        self.audio.wake();
        self.subs.wake();
        self.send(Msg::Stop);
    }
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Default)]
struct Hw {
    closed: bool,
    holders: usize,
}

/// A claim on the hardware: decoders may exist while one is alive.
pub(super) struct HwToken(Arc<Core>);

impl HwToken {
    /// Another claim for a thread that takes over decoders made under this one.
    pub fn share(&self) -> HwToken {
        lock(&self.0.hw).holders += 1;
        HwToken(self.0.clone())
    }
}

impl Drop for HwToken {
    fn drop(&mut self) {
        lock(&self.0.hw).holders -= 1;
        self.0.hw_cv.notify_all();
    }
}
