//! HeadStart: the film opened, its tracks picked, sought and its first few seconds loaded,
//! before the app's Play.
//!
//! An app starts one when a press of Play is likely soon: a title page opens, an episode
//! nears its end. A thread of its own connects, opens the film (`MANIFEST` over `core://`),
//! picks the tracks the player would, seeks to where playing will start, and reads from the
//! keyframe a little past that point. Then it waits, the session open. Over `core://` the
//! server holds the film's parsed index all the while (its warm cache), and its stream sits
//! where the head start left it.
//!
//! `Player::open_prepared` takes it as it is: no connecting, no `OPEN`, no `MANIFEST`, no
//! `SEEK`; the packets go to the decoders at once. Play pressed while it is still at work
//! waits for it rather than starting over, and once it has sought it hands over at once,
//! with what it has loaded so far: the player reads on from the same session. Dropped without Play (the app moved on), it is
//! halted at once: whatever it was waiting on is cut off, and its thread and connection end.
//!
//! Nothing here makes a decoder: the surface to draw on doesn't exist yet on a title page,
//! and a TV may have one hardware decoder for 4K, which the film playing now may hold.

use super::control;
use super::loader::{Primed, Roles};
use super::select;
use super::state::lock;
use super::Options;
use crate::platform::Platform;
use shared::bytes::{Halt, Source};
use shared::container::Demuxer;
use shared::error::{Error, Result};
use shared::media::Packet;
use shared::time::Us;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Loaded past the start before the head start rests: at least this, and at least what the
/// player waits for before it starts.
const AHEAD: Us = Us::from_ms(1500);
/// Never more than this many bytes held (a 4K remux runs near 10 MB a second).
const MAX_BYTES: usize = 48 << 20;
/// How often a wait looks at whether the player closed (it is also woken directly).
const POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadStartState {
    /// Connecting and opening the film.
    Opening,
    /// Seeking and loading the start.
    Loading,
    /// Ready for Play.
    Ready,
    /// It went wrong (or was halted); Play opens the film afresh, or reports why it can't.
    Failed,
}

/// What a finished head start hands the player.
pub(super) struct Warm {
    pub source: Source,
    pub demux: Box<dyn Demuxer>,
    /// The tracks it chose, and the start it sought to (clamped as the player does).
    pub roles: Roles,
    pub target: Us,
    pub primed: Primed,
    /// Play came before it had loaded all it meant to: it handed over what it had.
    pub early: bool,
}

struct Slot {
    state: HeadStartState,
    result: Option<Result<Warm>>,
    /// Media time loaded past the start.
    loaded: Us,
}

struct Inner {
    slot: Mutex<Slot>,
    cv: Condvar,
    halt: Arc<Halt>,
    /// Play is waiting: hand over as soon as the seek is made.
    early: AtomicBool,
}

impl Inner {
    fn set(&self, state: HeadStartState) {
        lock(&self.slot).state = state;
        self.cv.notify_all();
    }
}

/// A playback session being made ready before Play. Drop it to let it go.
pub struct HeadStart {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
    uri: String,
    attempt: String,
    start_at: Us,
    /// Handed to a player: dropping no longer halts it.
    handed: bool,
}

impl HeadStart {
    /// Starts making `uri` ready to play from `opts.start_at` with the tracks `opts.prefs`
    /// and `platform` would choose. Returns at once; the work goes on in the background.
    pub fn begin(uri: &str, platform: Arc<dyn Platform>, mut opts: Options) -> HeadStart {
        let halt = Arc::new(Halt::default());
        opts.http.halt = Some(halt.clone());
        let attempt = opts
            .http
            .attempt
            .clone()
            .unwrap_or_else(super::report::new_id);
        opts.http.attempt = Some(attempt.clone());
        let inner = Arc::new(Inner {
            slot: Mutex::new(Slot {
                state: HeadStartState::Opening,
                result: None,
                loaded: Us::ZERO,
            }),
            cv: Condvar::new(),
            halt,
            early: AtomicBool::new(false),
        });
        let start_at = opts.start_at;
        let (i, u) = (inner.clone(), uri.to_string());
        let thread = std::thread::Builder::new()
            .name("cp-head-start".into())
            .spawn(move || {
                let run = std::panic::AssertUnwindSafe(|| work(&i, &u, platform.as_ref(), &opts));
                let res = std::panic::catch_unwind(run)
                    .unwrap_or_else(|p| Err(Error::from_panic(p.as_ref())));
                let mut s = lock(&i.slot);
                s.state = if res.is_ok() {
                    HeadStartState::Ready
                } else {
                    HeadStartState::Failed
                };
                s.result = Some(res);
                i.cv.notify_all();
            });
        let inner2 = inner.clone();
        let thread = match thread {
            Ok(t) => Some(t),
            Err(e) => {
                let mut s = lock(&inner2.slot);
                s.state = HeadStartState::Failed;
                s.result = Some(Err(Error::Io(e)));
                None
            }
        };
        HeadStart {
            inner,
            thread,
            uri: uri.to_string(),
            attempt,
            start_at,
            handed: false,
        }
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The attempt id sent with this head start's connection and handed to `Player::open_prepared`.
    pub fn attempt_id(&self) -> &str {
        &self.attempt
    }

    /// Where it will start playing (as asked: the player clamps it to the film).
    pub fn start_at(&self) -> Us {
        self.start_at
    }

    pub fn state(&self) -> HeadStartState {
        lock(&self.inner.slot).state
    }

    /// Media time loaded past the start so far.
    pub fn loaded(&self) -> Us {
        lock(&self.inner.slot).loaded
    }

    /// Why it failed, once it has.
    pub fn error(&self) -> Option<String> {
        match &lock(&self.inner.slot).result {
            Some(Err(e)) => Some(e.to_string()),
            _ => None,
        }
    }

    /// Waits up to `timeout` for it to be ready (or fail); returns the state then.
    pub fn wait(&self, timeout: Duration) -> HeadStartState {
        let end = Instant::now() + timeout;
        let mut s = lock(&self.inner.slot);
        while s.result.is_none() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = self
                .inner
                .cv
                .wait_timeout(s, left.min(POLL))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        s.state
    }

    /// The halt its requests run under: the player's from the handover on.
    pub(super) fn halt(&self) -> Arc<Halt> {
        self.inner.halt.clone()
    }

    /// The finished session, waiting for it while `stop` says to go on; None when told to
    /// stop first. After this, dropping the head start doesn't halt what it handed over.
    pub(super) fn take(mut self, stop: impl Fn() -> bool) -> Option<Result<Warm>> {
        // Still at work: it stops loading once it has sought, and the player loads the rest.
        self.inner.early.store(true, Ordering::SeqCst);
        let res = {
            let mut s = lock(&self.inner.slot);
            loop {
                if let Some(r) = s.result.take() {
                    break Some(r);
                }
                if stop() {
                    break None;
                }
                s = self
                    .inner
                    .cv
                    .wait_timeout(s, POLL)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
        };
        if res.is_some() {
            self.handed = true;
            if let Some(t) = self.thread.take() {
                let _ = t.join(); // it has finished: the result is out
            }
        }
        res.map(|result| {
            let mut warm = result?;
            if !warm.early {
                warm.demux.head_start_idle(false)?;
            }
            Ok(warm)
        })
    }
}

impl Drop for HeadStart {
    /// Never waits on the network: the work under way is cut off, and the thread ends on its
    /// own (at once, unless the system holds it in a connect), dropping the connection.
    fn drop(&mut self) {
        if self.handed {
            return;
        }
        self.inner.halt.halt();
        // A finished head start's session lives in the slot: let it go now.
        let done = lock(&self.inner.slot).result.take();
        drop(done);
        if let Some(t) = self.thread.take() {
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

/// Opens, picks, seeks and loads: what `control` would do on Play, up to the decoders.
fn work(inner: &Inner, uri: &str, p: &dyn Platform, opts: &Options) -> Result<Warm> {
    let halted = || inner.halt.is_set();
    let (source, mut demux) = crate::source::open(uri, opts.http.clone())?;
    if halted() {
        return Err(Error::Cancelled);
    }
    inner.set(HeadStartState::Loading);
    // As `control` does on open: the tracks the server changes are asked for first, and the
    // session taken over keeps them.
    for line in select::adapt(demux.as_mut(), p, &opts.prefs) {
        p.log(&line);
    }
    let info = control::film_info(demux.as_ref(), opts);
    let (roles, texts) = control::pick_tracks(&info, p, &opts.prefs);
    demux.select(&roles.read(&texts));
    let target = control::clamp(opts.start_at, info.duration);
    let keyframe = demux.seek(target)?;
    let lead = roles.video.or(roles.audio);
    // With time before Play, build the same reserve as a slow landing. Play
    // can still take over immediately, even before the first packet arrives.
    let until = target.max(keyframe) + AHEAD.max(opts.start_reserve());
    let mut lead_until = Us::MIN;
    let mut audio_until = Us::MIN;
    let cap = MAX_BYTES.min(opts.buffer_bytes / 2);
    let (mut packets, mut bytes): (Vec<Packet>, usize) = (Vec::new(), 0);
    let (mut ended, mut early) = (false, false);
    loop {
        if halted() {
            return Err(Error::Cancelled);
        }
        if inner.early.load(Ordering::SeqCst) {
            early = true;
            break;
        }
        let p = match demux.read() {
            Ok(p) => p,
            Err(Error::Eof) => {
                ended = true;
                break;
            }
            Err(e) => return Err(e),
        };
        if Some(p.track) == lead {
            lead_until = lead_until.max(p.pts);
            lock(&inner.slot).loaded = (lead_until - target).max(Us::ZERO);
        }
        if Some(p.track) == roles.audio {
            audio_until = audio_until.max(p.pts);
        }
        // Interleaved audio can trail the picture. Bound the wait for a track
        // with a gap, in addition to the byte cap and the early handover above.
        let reached = lead_until >= until
            && (roles.audio.is_none()
                || audio_until >= until
                || lead_until >= until + Us::from_secs(2));
        bytes += p.data.len();
        packets.push(p);
        if reached || bytes >= cap || lead.is_none() {
            break;
        }
    }
    if !early {
        demux.head_start_idle(true)?;
    }
    Ok(Warm {
        source,
        demux,
        roles,
        target,
        primed: Primed {
            keyframe,
            packets,
            ended,
        },
        early,
    })
}
