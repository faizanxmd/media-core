//! The media clock: which media time is "now".
//!
//! Sound leads. While audio plays, the clock follows the hardware's own report of what is
//! being heard, so picture can never drift from sound. Video asks the clock when each frame is
//! due and hands that exact moment to the decoder. Without audio (or before the hardware
//! reports) the clock runs on the system's monotonic time.

use crate::time::Us;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Not moving: paused, buffering, or seeking.
    Stopped,
    /// Waiting for audio to start: holds still until `sync_audio`, or until `start` gives up waiting.
    AwaitingAudio,
    Running,
}

/// An audio report this far off starts snap confirmation (two agreeing reports snap).
const SNAP: Us = Us::from_ms(40);
/// Maximum clock nudge from a single unconfirmed outlier (`> SNAP`). However large, one report
/// alone never moves the clock further: a bogus hardware timestamp would jump the picture.
const OUTLIER_STEP: Us = Us::from_ms(4);
/// While gliding, the clock moves at most this fraction faster or slower than real time.
const GLIDE_RATE: i64 = 10; // 1/10: 10 %
/// Gliding ends once the clock is this close to the sound.
const GLIDE_DONE: Us = Us::from_ms(4);

#[derive(Debug)]
struct State {
    mode: Mode,
    /// Media time at monotonic `at_ns`.
    media: Us,
    at_ns: i64,
    /// True while the anchor comes from the audio hardware.
    from_audio: bool,
    /// When the clock last started: an audio report from before then is from before a pause
    /// (some TVs repeat it after resuming), and taken as is it would jump the clock by the pause.
    started_ns: i64,
    /// When the last audio report taken was made: the same report again is no news (taken
    /// twice, the smoothing would move the clock twice for one report).
    report_ns: i64,
    /// New sound joined a running clock (a sound switch): its reports pull the clock over
    /// gently, never faster than `GLIDE_RATE`, until the two agree, instead of jumping the
    /// picture by the new output's latency.
    glide: bool,
    /// Sign (`-1` or `+1`) of one unconfirmed outlier (`> SNAP`): a second
    /// consecutive report off by `> SNAP` in the same direction confirms a real jump and snaps,
    /// while a single noisy TV `AudioTimestamp` glitch is damped instead.
    pending_snap: Option<i8>,
}

pub struct Clock {
    s: Mutex<State>,
}

impl Default for Clock {
    fn default() -> Self {
        Clock {
            s: Mutex::new(State {
                mode: Mode::Stopped,
                media: Us::ZERO,
                at_ns: 0,
                from_audio: false,
                started_ns: 0,
                report_ns: i64::MIN,
                glide: false,
                pending_snap: None,
            }),
        }
    }
}

impl Clock {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.s.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn mode(&self) -> Mode {
        self.lock().mode
    }

    pub fn running(&self) -> bool {
        self.lock().mode == Mode::Running
    }

    pub fn gliding(&self) -> bool {
        self.lock().glide
    }

    /// The media time at monotonic `now_ns`.
    pub fn now(&self, now_ns: i64) -> Us {
        let s = self.lock();
        match s.mode {
            Mode::Running => s.media + Us((now_ns - s.at_ns) / 1000),
            _ => s.media,
        }
    }

    /// When `pts` is due, in monotonic ns; `None` while the clock is not running.
    pub fn due_ns(&self, pts: Us) -> Option<i64> {
        let s = self.lock();
        (s.mode == Mode::Running).then(|| s.at_ns + (pts - s.media).0 * 1000)
    }

    /// Stops at the current time.
    pub fn stop(&self, now_ns: i64) {
        let mut s = self.lock();
        if s.mode == Mode::Running {
            s.media = s.media + Us((now_ns - s.at_ns) / 1000);
        }
        s.mode = Mode::Stopped;
        s.at_ns = now_ns;
        s.from_audio = false;
        s.glide = false;
        s.pending_snap = None;
    }

    /// Jumps to `media` and stops there (a seek).
    pub fn set(&self, media: Us, now_ns: i64) {
        let mut s = self.lock();
        *s = State {
            mode: Mode::Stopped,
            media,
            at_ns: now_ns,
            from_audio: false,
            started_ns: now_ns,
            report_ns: i64::MIN,
            glide: false,
            pending_snap: None,
        };
    }

    /// New sound is joining the running clock (or will when it starts): the next reports pull
    /// the clock over at most `GLIDE_RATE`, so the picture never jumps or stalls for it.
    pub fn glide(&self) {
        let mut s = self.lock();
        s.glide = true;
        s.pending_snap = None;
    }

    /// Starts from where it stands. With `wait_audio`, holds until audio reports in.
    pub fn start(&self, now_ns: i64, wait_audio: bool) {
        let mut s = self.lock();
        if s.mode == Mode::Running {
            return;
        }
        s.mode = if wait_audio {
            Mode::AwaitingAudio
        } else {
            Mode::Running
        };
        s.at_ns = now_ns;
        s.started_ns = now_ns;
        s.pending_snap = None;
    }

    /// Gives up waiting for audio and runs on system time. The sound has been playing since
    /// the clock started (the hardware just never said so), so the clock runs from then, not
    /// from now: starting from now would leave the picture behind the sound by the whole wait,
    /// for good. A report that does come late is glided to rather than jumped to.
    pub fn force_run(&self, now_ns: i64) {
        let mut s = self.lock();
        if s.mode == Mode::AwaitingAudio {
            let elapsed = Us((now_ns - s.started_ns).max(0) / 1000);
            s.mode = Mode::Running;
            s.media += elapsed;
            s.at_ns = now_ns;
            s.glide = true;
            s.pending_snap = None;
        }
    }

    /// The audio hardware says `media` was heard at `at_ns`. Starts a waiting clock; keeps a
    /// running one on the audio's time. Ignored while stopped, or from before the clock started
    /// (the report is stale). Returns the correction applied, for stats.
    pub fn sync_audio(&self, media: Us, at_ns: i64) -> Option<Us> {
        self.sync(media, at_ns, false)
    }

    /// Like `sync_audio`, for the first report after the audio lane moved its anchor over a
    /// gap (or overlap) in the file: that jump is known to be real, so it is taken at once
    /// instead of waiting for a second report to confirm it.
    pub fn sync_audio_gap(&self, media: Us, at_ns: i64) -> Option<Us> {
        self.sync(media, at_ns, true)
    }

    fn sync(&self, media: Us, at_ns: i64, gap: bool) -> Option<Us> {
        let mut s = self.lock();
        if at_ns < s.started_ns || at_ns <= s.report_ns {
            return None;
        }
        if s.mode != Mode::Stopped {
            s.report_ns = at_ns;
        }
        match s.mode {
            Mode::Stopped => None,
            Mode::AwaitingAudio => {
                s.mode = Mode::Running;
                s.media = media;
                s.at_ns = at_ns;
                s.from_audio = true;
                s.pending_snap = None;
                Some(Us::ZERO)
            }
            // A gap is a jump in the media itself, not the output's latency: never glided.
            Mode::Running if s.glide && !gap => {
                let ours = s.media + Us((at_ns - s.at_ns) / 1000);
                let err = media - ours;
                let most = Us(((at_ns - s.at_ns) / 1000 / GLIDE_RATE).max(0));
                let step = Us(err.0.clamp(-most.0, most.0));
                s.media = ours + step;
                s.at_ns = at_ns;
                s.from_audio = true;
                s.pending_snap = None;
                if (err - step).0.abs() <= GLIDE_DONE.0 {
                    s.glide = false;
                }
                Some(err)
            }
            Mode::Running => {
                // Reports are noisy (a TV without hardware timestamps reports in 10-40 ms
                // steps, and occasional spikes hit 50-120 ms; a HAL fresh from a flush can
                // report a position from hours before), so small errors are taken in eighths.
                // An outlier (`> SNAP`), however large, is damped softly until a second
                // consecutive report agrees on the direction. A gap the lane applied is real
                // and snaps at once.
                let ours = s.media + Us((at_ns - s.at_ns) / 1000);
                let err = media - ours;
                let abs = err.0.abs();
                let dir = if err.0 >= 0 { 1i8 } else { -1i8 };
                s.media = if gap && abs > SNAP.0 {
                    s.pending_snap = None;
                    s.glide = false;
                    media
                } else if abs > SNAP.0 {
                    if s.pending_snap == Some(dir) {
                        s.pending_snap = None;
                        media
                    } else {
                        s.pending_snap = Some(dir);
                        ours + Us((err.0 / 8).clamp(-OUTLIER_STEP.0, OUTLIER_STEP.0))
                    }
                } else {
                    s.pending_snap = None;
                    ours + Us(err.0 / 8)
                };
                s.at_ns = at_ns;
                s.from_audio = true;
                Some(err)
            }
        }
    }

    pub fn from_audio(&self) -> bool {
        self.lock().from_audio
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_smooths_audio_and_snaps_confirmed_jumps_or_gaps() {
        let ms = 1_000_000i64;
        let c = Clock::default();
        c.set(Us::from_secs(10), 0);
        c.start(1000 * ms, false);
        assert_eq!(c.now(2000 * ms), Us::from_secs(11));
        assert_eq!(
            c.sync_audio(Us::from_ms(10_992), 2000 * ms),
            Some(Us::from_ms(-8))
        );
        assert_eq!(c.now(2000 * ms), Us::from_ms(10_999));

        // Single outlier is damped; a second agreeing report snaps.
        c.sync_audio(Us::from_ms(10_600), 2100 * ms);
        assert_eq!(c.now(2100 * ms), Us::from_ms(11_095));
        c.sync_audio(Us::from_ms(10_620), 2120 * ms);
        assert_eq!(c.now(2120 * ms), Us::from_ms(10_620));

        // Explicit media gap snaps immediately.
        c.sync_audio_gap(Us::from_ms(12_000), 2200 * ms);
        assert_eq!(c.now(2200 * ms), Us::from_ms(12_000));
        c.stop(3000 * ms);
        assert_eq!(c.due_ns(Us::ZERO), None);
    }

    #[test]
    fn glide_and_force_run_converge_without_snapping() {
        let ms = 1_000_000i64;
        let c = Clock::default();
        c.set(Us::from_secs(100), 0);
        c.start(1000 * ms, true);
        assert_eq!(c.now(1500 * ms), Us::from_secs(100));
        c.force_run(1800 * ms);
        assert!(c.running() && c.gliding());
        assert_eq!(c.now(1800 * ms), Us::from_ms(100_800));
        c.sync_audio(Us::from_ms(100_800), 1900 * ms);
        assert_eq!(c.now(1900 * ms), Us::from_ms(100_890));
        c.set(Us::ZERO, 2000 * ms);
        assert!(!c.gliding());
    }
}
