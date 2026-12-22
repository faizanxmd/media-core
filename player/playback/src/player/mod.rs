//! One player, its threads, and the API the app uses.
//!
//! ```text
//!             ┌──────────── control (state machine, owns decisions) ◀── commands from the app
//!             │   events ▲           ▲            ▲
//!   loader ───┼─▶ video queue ─▶ video lane ─▶ decoder ─▶ screen   (frames released on the clock)
//!   (demuxer) ├─▶ audio queue ─▶ audio lane ─▶ decoder/passthrough ─▶ speakers ─▶ clock
//!             └─▶ subs queue  ─▶ subtitle lane ─▶ cues for the app
//! ```
//!
//! Each arrow is a queue tagged with a seek generation. A seek is: bump the generation, clear the
//! queues, point the loader at the keyframe. Lanes see the new generation, flush, and drop what
//! comes before the target. Control starts the clock when the lanes and the playback reserve are ready.
//!
//! Two things make it feel quicker than it is:
//!
//! - **HeadStart**: on a title page (or near the end of an episode) the app starts a `HeadStart`.
//!   It opens the film, picks the tracks, seeks to where playing will start and loads the
//!   first few seconds, all before Play. `Player::open_prepared` takes that live session
//!   as it is, so Play goes straight to the decoders.
//! - **Scrubbing**: `Player::scrub` shows the keyframe at or before each point the app drags
//!   to, one picture per step (over `core://` the server sends just that packet), with the
//!   sound held paused; `Player::commit_scrub` plays on from where the drag ended.

mod audio;
mod clock;
mod control;
mod head_start;
mod loader;
mod queue;
pub mod report;
mod select;
mod state;
mod subs;
mod video;

pub use self::clock::Clock;
pub use self::head_start::{HeadStart, HeadStartState};
pub use self::select::Prefs;
pub use crate::subtitles::Cue;

use self::report::Command;
use self::state::{lock, Core, Msg};
use crate::platform::Platform;
use shared::bytes::{Halt, HttpOptions};
use shared::media::{Chapter, Kind, TrackId};
use shared::time::Us;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;

#[derive(Clone, Debug)]
pub struct Options {
    pub http: HttpOptions,
    pub prefs: Prefs,
    /// Read ahead this much media time.
    pub buffer_ahead: Us,
    /// Never hold more than this many bytes of packets (the TV has 3 GB of RAM).
    pub buffer_bytes: usize,
    /// Packets kept after playing, so skipping back needs no network.
    pub history: Us,
    pub history_bytes: usize,
    /// The sound's history (DTS-HD runs near 4 Mbit/s: 16 MB keeps 30 s of it).
    pub audio_history_bytes: usize,
    /// Picture subtitles held unpacked (a Blu-ray line is up to a few MB).
    pub subtitle_bitmap_bytes: usize,
    /// Start or resume once this much is loaded (or the file ends).
    pub start_after: Us,
    pub resume_after: Us,
    /// Where to begin.
    pub start_at: Us,
    /// Subtitle files beside the video, listed as extra tracks.
    pub sidecars: Vec<crate::subtitles::Sidecar>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            // The packet history is the back buffer, so the byte cache only needs read-ahead.
            http: HttpOptions {
                cache: 40 << 20,
                read_ahead: 16 << 20,
                ..HttpOptions::default()
            },
            prefs: Prefs::default(),
            buffer_ahead: Us::from_secs(40),
            buffer_bytes: 160 << 20,
            history: Us::from_secs(30),
            history_bytes: 72 << 20,
            audio_history_bytes: 16 << 20,
            subtitle_bitmap_bytes: 48 << 20,
            start_after: Us::from_ms(800),
            resume_after: Us::from_ms(2500),
            start_at: Us::ZERO,
            sidecars: Vec::new(),
        }
    }
}

impl Options {
    /// Shared by head start and cold landings. Leave headroom for interleaved
    /// audio before the loader stops at its video limit.
    fn start_reserve(&self) -> Us {
        self.resume_after
            .min(Us(self.buffer_ahead.0 / 2))
            .max(self.start_after)
    }

    /// The most the buffers above can hold, together.
    pub fn memory(&self) -> usize {
        self.buffer_bytes
            + self.history_bytes
            + self.audio_history_bytes
            + self.subtitle_bitmap_bytes
            + self.http.cache
    }

    /// Over `core://` there is no HTTP byte cache: move its budget into the forward packet
    /// buffer and drop HTTP read-ahead before creating the queues and loader.
    pub fn fit_uri(&mut self, uri: &str) {
        if crate::source::is_stream(uri) {
            self.buffer_bytes = self.buffer_bytes.saturating_add(self.http.cache);
            self.http.cache = 0;
            self.http.read_ahead = 0;
        }
    }

    /// Fits every buffer the player holds to a device with `ram` bytes: a tenth of it, at
    /// least 96 MB, never more than set. A 4 GB TV keeps them; tighter 1.5–2 GB TVs shrink
    /// subtitle bitmaps and back-history first so the forward packet buffer stays near 120 MB
    /// or above instead of shrinking equally with everything else.
    pub fn fit_memory(&mut self, ram: u64) {
        let full = self.memory() as u64;
        let budget = (ram / 10).max(96 << 20).min(full);
        if budget >= full {
            self.http.read_ahead = self.http.read_ahead.min(self.http.cache / 2);
            return;
        }
        let mut left = (full - budget) as usize;

        // Trims `fields` (each `(value, floor)`) proportionally to their slack above `floor`,
        // cutting exact `left.min(total_slack)` bytes.
        fn trim(fields: &mut [(&mut usize, usize)], left: &mut usize) {
            if *left == 0 {
                return;
            }
            let slack: usize = fields
                .iter()
                .map(|(v, floor)| v.saturating_sub(*floor))
                .sum();
            if slack == 0 {
                return;
            }
            if *left >= slack {
                for (v, floor) in fields.iter_mut() {
                    let take = v.saturating_sub(*floor);
                    **v -= take;
                    *left -= take;
                }
                return;
            }
            let want = *left;
            let mut taken = 0usize;
            for (v, floor) in fields.iter_mut() {
                let s = v.saturating_sub(*floor);
                let take = ((s as u128 * want as u128) / slack as u128) as usize;
                **v -= take;
                taken += take;
            }
            let mut rem = want - taken;
            for (v, floor) in fields.iter_mut() {
                if rem == 0 {
                    break;
                }
                let extra = v.saturating_sub(*floor).min(rem);
                **v -= extra;
                rem -= extra;
            }
            *left = 0;
        }

        // 1. Shrink secondary pools (subtitle bitmaps, video/audio back-history) down to modest
        //    floors before touching forward buffering.
        let min_sub = self.subtitle_bitmap_bytes.min(6 << 20);
        let min_hist = self.history_bytes.min(8 << 20);
        let min_ahist = self.audio_history_bytes.min(2 << 20);
        trim(
            &mut [
                (&mut self.subtitle_bitmap_bytes, min_sub),
                (&mut self.history_bytes, min_hist),
                (&mut self.audio_history_bytes, min_ahist),
            ],
            &mut left,
        );

        // 2. Next trim HTTP byte cache (down to 16 MiB) before touching `buffer_bytes`.
        let min_http = self.http.cache.min(16 << 20);
        trim(&mut [(&mut self.http.cache, min_http)], &mut left);

        // 3. Trim `buffer_bytes` down to a 120 MiB floor (holds on >= 1.5 GB devices).
        let min_buf = self.buffer_bytes.min(120 << 20);
        trim(&mut [(&mut self.buffer_bytes, min_buf)], &mut left);

        // 4. Below ~1.5 GB, scale the floored pools proportionally to stay within `budget`.
        if left > 0 {
            let cur = self.memory() as u64;
            let scale = |x: usize| (x as u64 * budget / cur.max(1)) as usize;
            self.buffer_bytes = scale(self.buffer_bytes);
            self.history_bytes = scale(self.history_bytes);
            self.audio_history_bytes = scale(self.audio_history_bytes);
            self.subtitle_bitmap_bytes = scale(self.subtitle_bitmap_bytes);
            self.http.cache = scale(self.http.cache);
        }
        self.http.read_ahead = self.http.read_ahead.min(self.http.cache / 2);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekMode {
    /// Land on the exact time: decode from the keyframe before it, showing nothing in between.
    Exact,
    /// Land on the keyframe at or before the time: instant, can be up to a GOP early.
    Keyframe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Opening the file and choosing decoders.
    Opening,
    /// Filling the buffer (after opening, a seek, or running dry).
    Buffering,
    /// Ready: playing or paused, depending on `Snapshot::playing`.
    Ready,
    Ended,
    Failed,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Opening => "opening",
            Phase::Buffering => "buffering",
            Phase::Ready => "ready",
            Phase::Ended => "ended",
            Phase::Failed => "failed",
        }
    }
}

/// A track as the app shows it.
#[derive(Clone, Debug)]
pub struct TrackInfo {
    pub id: TrackId,
    pub kind: Kind,
    pub language: String,
    pub name: String,
    /// "DD+ 5.1", "PGS", "HEVC Main 10 HDR10".
    pub codec: String,
    /// The codec as a MIME type ("audio/eac3", "application/pgs"), for apps that think in those.
    pub mime: &'static str,
    pub channels: u16,
    pub width: u32,
    pub height: u32,
    /// Frame rate for video tracks, when known.
    pub fps: Option<f64>,
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub commentary: bool,
    /// False when this device cannot play it.
    pub playable: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Opened {
    pub duration: Option<Us>,
    pub tracks: Vec<TrackInfo>,
    pub chapters: Vec<Chapter>,
    pub video: Option<TrackId>,
    pub audio: Option<TrackId>,
    pub subtitle: Option<TrackId>,
    pub keyframes: Vec<Us>,
}

#[derive(Clone, Debug)]
pub enum Event {
    Opened(Opened),
    Phase(Phase),
    /// The picture's size and pixel aspect, for the layout.
    VideoSize {
        width: u32,
        height: u32,
        aspect: f32,
    },
    /// The first picture after opening or a seek is on screen.
    FirstFrame,
    /// Subtitles to show changed.
    Cues(Vec<Cue>),
    /// The network is struggling; playback continues when it recovers.
    Network {
        trouble: bool,
        /// The server is there, and is itself waiting for the film.
        film_late: bool,
        /// The film's own source (TorBox) doesn't answer, but up to here the server has the film.
        saved_until: Option<Us>,
    },
    Error {
        kind: &'static str,
        message: String,
    },
    /// The audio or subtitle choice took effect.
    TracksChanged {
        audio: Option<TrackId>,
        subtitle: Option<TrackId>,
    },
}

impl From<&shared::Error> for Event {
    fn from(e: &shared::Error) -> Event {
        Event::Error {
            kind: e.kind(),
            message: e.to_string(),
        }
    }
}

pub trait Listener: Send + Sync {
    fn event(&self, e: Event);
}

impl<F: Fn(Event) + Send + Sync> Listener for F {
    fn event(&self, e: Event) {
        self(e)
    }
}

/// Live numbers for the app's stats panel and progress bar.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub phase: Option<Phase>,
    pub playing: bool,
    /// Between `Player::scrub` and `commit_scrub` (or a seek).
    pub scrubbing: bool,
    pub position: Us,
    pub duration: Option<Us>,
    /// Loaded up to here.
    pub buffered: Us,
    pub stats: Stats,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub video_decoder: String,
    pub video_codec: String,
    pub audio_path: String,
    pub width: u32,
    pub height: u32,
    pub frames_shown: u64,
    pub frames_dropped: u64,
    /// Frames decoded only to reach an exact seek target.
    pub frames_skipped: u64,
    /// How late shown frames were handed over, on average (negative: early, as intended).
    pub avg_lateness_ms: f32,
    /// The last correction the audio clock made to the system clock.
    pub audio_drift_ms: f32,
    pub buffer_bytes: u64,
    pub buffer_ahead_ms: i64,
    pub network_rate: u64,
    /// Bytes the film's source has taken in so far.
    pub network_bytes: u64,
    pub reconnects: u32,
    /// Time from open (or seek) to first frame. With `Player::open_prepared`: from Play.
    pub startup_ms: u32,
    pub last_seek_ms: u32,
    pub video_stalls: u32,
    /// The player started from a `HeadStart`'s session (false: it opened the film itself).
    pub prewarmed: bool,
    /// The head start handed over before it had loaded all it meant to (Play came mid-load).
    pub prewarm_early: bool,
    /// Sound switches that left the picture playing (the rest were seeks).
    pub seamless_audio_switches: u32,
    /// Preview pictures shown while scrubbing, and how long the last and the slowest took
    /// from the app's `scrub` to the screen.
    pub scrub_frames: u32,
    pub last_scrub_ms: u32,
    pub max_scrub_ms: u32,
    pub avg_scrub_ms: f32,
    /// Bytes taken in while scrubbing (stale reads cut short included).
    pub scrub_bytes: u64,
}

pub struct Player {
    core: Arc<Core>,
    threads: Vec<JoinHandle<()>>,
}

impl Player {
    /// Opens `uri` and starts loading. Events arrive on `listener` from the player's threads.
    pub fn open(
        uri: &str,
        platform: Arc<dyn Platform>,
        listener: Arc<dyn Listener>,
        opts: Options,
    ) -> Player {
        let halt = Arc::new(Halt::default());
        Player::start(
            control::Start::Uri(uri.to_string()),
            halt,
            platform,
            listener,
            opts,
        )
    }

    /// Plays the session `head_start` opened: no connecting, no opening, no seeking, and what it
    /// loaded goes to the decoders at once. Still opening? This waits for it rather than
    /// starting over. If it failed on the network, the film is opened afresh; any other
    /// failure is the player's (`Phase::Failed`), as it would have been opening it here.
    ///
    /// `opts` should be what the head start was started with: a different `start_at` or tracks
    /// keep the open session but seek it again.
    pub fn open_prepared(
        head_start: HeadStart,
        platform: Arc<dyn Platform>,
        listener: Arc<dyn Listener>,
        opts: Options,
    ) -> Player {
        // The head start's requests are the player's now: closing the player cuts them off.
        let halt = head_start.halt();
        Player::start(
            control::Start::Prepared(head_start),
            halt,
            platform,
            listener,
            opts,
        )
    }

    fn start(
        start: control::Start,
        halt: Arc<Halt>,
        platform: Arc<dyn Platform>,
        listener: Arc<dyn Listener>,
        opts: Options,
    ) -> Player {
        let (uri, attempt) = match &start {
            control::Start::Uri(u) => (u.as_str(), None),
            control::Start::Prepared(pw) => (pw.uri(), Some(pw.attempt_id().to_string())),
        };
        let (tx, rx) = mpsc::channel();
        let core = Arc::new(Core::new(uri, attempt, platform, listener, opts, tx, halt));
        // Until the file is open and the clock set, the position is where it will start.
        *lock(&core.asked) = Some(core.opts.start_at);
        let c = core.clone();
        let control = std::thread::Builder::new()
            .name("cp-control".into())
            .spawn(move || {
                let run = std::panic::AssertUnwindSafe(|| control::run(c.clone(), rx, start));
                if let Err(p) = std::panic::catch_unwind(run) {
                    c.crashed(shared::Error::from_panic(p.as_ref()));
                }
            })
            .expect("spawn control thread");
        Player {
            core,
            threads: vec![control],
        }
    }

    /// Notes what the app asks for, and how things stood when it did.
    fn asked(&self, c: Command, at: Option<Us>) {
        self.core.report.command(c, at, self.core.sample());
    }

    pub fn play(&self) {
        self.asked(Command::Play, None);
        self.core.send(Msg::Play(true));
    }
    pub fn pause(&self) {
        self.asked(Command::Pause, None);
        self.core.send(Msg::Play(false));
    }
    pub fn seek(&self, to: Us, mode: SeekMode) {
        self.asked(Command::Seek, Some(to));
        *lock(&self.core.asked) = Some(to);
        self.core.send(Msg::Seek(to, mode));
    }
    /// Skips `delta` (±) from where the film is, the way a remote's tap does: onto a keyframe
    /// near the target when the file has one there (instant: one picture to decode), else
    /// exactly to the target, never short of it or back where it began. Served from the
    /// buffer when it holds the target.
    pub fn skip(&self, delta: Us) {
        self.asked(Command::Skip, Some(delta));
        self.core.send(Msg::Skip(delta));
    }
    /// Shows the keyframe at or before `to` as a preview, while the app drags through the
    /// film: the sound pauses (once) and the clock stands at `to`. Call it as often as the
    /// drag moves; a step not yet shown is passed over for a newer one. End the drag with
    /// `commit_scrub` (or `seek`).
    pub fn scrub(&self, to: Us) {
        self.asked(Command::Scrub, Some(to));
        *lock(&self.core.asked) = Some(to);
        self.core.send(Msg::Scrub(to));
    }
    /// Says a drag the app shows with its own thumbnails rests near `to`, so the source can
    /// fetch what a landing there needs ahead of time (over `core://`, a server that lists
    /// `FEATURE_SCRUB_HINT` warms its cache once the drag settles). Nothing moves: not the
    /// picture, the clock or the position. Cheap; call it as the drag moves.
    pub fn scrub_hint(&self, to: Us) {
        self.core.send(Msg::ScrubHint(to));
    }
    /// Ends a drag at `to`: playing (or paused, as the app had it) from there, with sound,
    /// subtitles and the picture in step.
    pub fn commit_scrub(&self, to: Us, mode: SeekMode) {
        self.asked(Command::CommitScrub, Some(to));
        *lock(&self.core.asked) = Some(to);
        self.core.send(Msg::CommitScrub(to, mode));
    }
    pub fn select_audio(&self, id: TrackId) {
        self.asked(Command::Audio, None);
        self.core.send(Msg::Audio(id));
    }
    pub fn select_subtitle(&self, id: Option<TrackId>) {
        self.asked(Command::Subtitle, None);
        self.core.send(Msg::Subtitle(id));
    }
    pub fn set_volume(&self, v: f32) {
        self.core.set_volume(v);
    }
    /// Current position and stats; cheap, call it every frame if needed.
    pub fn snapshot(&self) -> Snapshot {
        self.core.snapshot()
    }
    /// Subtitles showing at the current position.
    pub fn cues(&self) -> Vec<Cue> {
        self.core.cues_now()
    }
    /// This playing's id, shared by every report about it.
    pub fn attempt_id(&self) -> &str {
        self.core.report.id()
    }
    /// The app says what its screen shows: `ui_spinner`, `ui_warning`, `ui_freeze`, or
    /// `ui_telemetry` (that it will say so).
    pub fn on_screen(&self, kind: &str, detail: &str) {
        self.core.report.on_screen(kind, detail);
    }
    /// What this playing was like so far, as JSON (`report`): for the app to send to its
    /// server now and then, and once more as it closes.
    pub fn report(&self) -> String {
        self.core.report.to_json(&self.core.snapshot())
    }
    /// The app closes the playing: ahead of `drop`, so a last `report()` says how it ended.
    pub fn mark_closed(&self) {
        self.core.report.closed();
    }
}

/// The longest closing waits for the decoders to let go of the app's surface.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

impl Drop for Player {
    /// Returns as soon as no decoder is left; it never waits on the network. A thread still
    /// inside a network read finishes on its own when the read gives up (it was cancelled).
    fn drop(&mut self) {
        self.core.report.closed();
        self.core.shutdown();
        self.core.close_hw(CLOSE_WAIT);
        for t in self.threads.drain(..) {
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::state::Core;
    use super::Options;
    use crate::sim::{SimConfig, SimPlatform};
    use shared::bytes::Halt;
    use std::sync::{mpsc, Arc};

    const MIB: usize = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn budget_for(ram: u64) -> usize {
        let full = Options::default().memory() as u64;
        (ram / 10).max(96 << 20).min(full) as usize
    }

    #[test]
    fn buffers_fit_the_device() {
        let full = Options::default().memory();
        let mut tv = Options::default();
        tv.fit_memory(4 * GIB);
        assert_eq!(tv.memory(), full);
        let mut stick = Options::default();
        stick.fit_memory(512 << 20);
        assert!((stick.memory() as i64 - (96 << 20)).abs() < 1 << 20);
        assert!(stick.http.read_ahead <= stick.http.cache / 2);
    }

    #[test]
    fn fit_memory_prioritizes_forward_buffer_across_ram_tiers() {
        let cases = [
            // (ram, min_http_buf_mib, min_core_buf_mib)
            (GIB, 75, 85),
            (1536 << 20, 120, 135),
            (2 * GIB, 155, 185),
            (4 * GIB, 160, 200),
        ];
        for (ram, min_http_mib, min_core_mib) in cases {
            let budget = budget_for(ram);
            let mut http = Options::default();
            http.fit_memory(ram);
            assert!(
                http.memory() <= budget,
                "ram={ram}: memory {} > budget {budget}",
                http.memory()
            );
            assert!(
                http.buffer_bytes >= min_http_mib * MIB,
                "ram={ram}: HTTP buffer_bytes={} MiB < {min_http_mib} MiB",
                http.buffer_bytes / MIB
            );
            assert!(http.http.read_ahead <= http.http.cache / 2);

            let mut stream = http.clone();
            stream.fit_uri("core://10.0.0.2:9000/Movies/Sample/Sample.mkv");
            assert_eq!(stream.http.cache, 0);
            assert_eq!(stream.http.read_ahead, 0);
            assert_eq!(stream.memory(), http.memory());
            assert!(stream.memory() <= budget);
            assert!(
                stream.buffer_bytes >= min_core_mib * MIB,
                "ram={ram}: core:// buffer_bytes={} MiB < {min_core_mib} MiB",
                stream.buffer_bytes / MIB
            );
        }
    }

    #[test]
    fn core_new_reclaims_http_cache_only_for_core_uris() {
        let make = |uri: &str, ram: u64| {
            let mut opts = Options::default();
            opts.fit_memory(ram);
            let (tx, _rx) = mpsc::channel();
            let platform = Arc::new(SimPlatform::new(SimConfig::default()));
            let listener = Arc::new(|_| {});
            Core::new(
                uri,
                None,
                platform,
                listener,
                opts,
                tx,
                Arc::new(Halt::default()),
            )
        };

        for ram in [GIB, 1536 << 20, 2 * GIB, 4 * GIB] {
            let http = make("http://10.0.0.2:8080/Movies/Sample/Sample.mkv", ram);
            let core = make("core://10.0.0.2:9000/Movies/Sample/Sample.mkv", ram);
            assert!(http.opts.http.cache > 0);
            assert_eq!(core.opts.http.cache, 0);
            assert_eq!(core.opts.http.read_ahead, 0);
            assert_eq!(
                core.opts.buffer_bytes,
                http.opts.buffer_bytes + http.opts.http.cache
            );
            assert_eq!(core.opts.memory(), http.opts.memory());
            assert!(core.opts.memory() <= budget_for(ram));
        }
    }
}
