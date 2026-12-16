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
/// An audio report this far off is an unmistakable jump: snap immediately without waiting.
const HARD_SNAP: Us = Us::from_ms(150);
/// Maximum clock nudge from a single unconfirmed outlier in `(SNAP, HARD_SNAP]`.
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
    /// Sign (`-1` or `+1`) of one unconfirmed outlier in `(SNAP, HARD_SNAP]`: a second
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

    pub fn gliding(&self) -> bool {
        self.lock().glide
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

    /// Gives up waiting for audio and runs on system time.
    pub fn force_run(&self, now_ns: i64) {
        let mut s = self.lock();
        if s.mode == Mode::AwaitingAudio {
            s.mode = Mode::Running;
            s.at_ns = now_ns;
        }
    }

    /// The audio hardware says `media` was heard at `at_ns`. Starts a waiting clock; keeps a
    /// running one on the audio's time. Ignored while stopped, or from before the clock started
    /// (the report is stale). Returns the correction applied, for stats.
    pub fn sync_audio(&self, media: Us, at_ns: i64) -> Option<Us> {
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
            Mode::Running if s.glide => {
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
                // steps, and occasional spikes hit 50-120 ms), so small errors are taken in
                // eighths. A single medium outlier (`SNAP..=HARD_SNAP`) is damped softly until
                // a second consecutive report agrees on the direction; a huge jump (`> HARD_SNAP`)
                // snaps at once.
                let ours = s.media + Us((at_ns - s.at_ns) / 1000);
                let err = media - ours;
                let abs = err.0.abs();
                let dir = if err.0 >= 0 { 1i8 } else { -1i8 };
                s.media = if abs > HARD_SNAP.0 {
                    s.pending_snap = None;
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
    fn new_sound_pulls_a_running_clock_over_gently() {
        let c = Clock::default();
        c.set(Us::from_secs(10), 0);
        c.start(0, false);
        c.glide();
        // The new output is 120 ms behind the picture (its latency): no jump back; 10 % of
        // the 100 ms since the last anchor at most.
        let ms = 1_000_000i64;
        c.sync_audio(Us::from_ms(10_100 - 120), 100 * ms);
        assert_eq!(c.now(100 * ms), Us::from_ms(10_090));
        assert!(c.gliding());
        // It keeps closing in, report by report, never faster.
        let mut t = 100;
        let mut heard = 10_100 - 120;
        let mut last = c.now(100 * ms);
        while c.gliding() {
            t += 20;
            heard += 20;
            c.sync_audio(Us::from_ms(heard), t * ms);
            let now = c.now(t * ms);
            let moved = (now - last).0;
            assert!(
                (18_000..=22_000).contains(&moved),
                "moved {moved} us in 20 ms"
            );
            last = now;
            assert!(t < 2_000, "never caught up");
        }
        // Then it follows the sound as ever.
        assert!((c.now(t * ms) - Us::from_ms(heard)).0.abs() <= GLIDE_DONE.0);
        // A seek ends any glide.
        c.glide();
        c.set(Us::ZERO, t * ms);
        assert!(!c.gliding());
    }

    #[test]
    fn runs_stops_and_follows_audio() {
        let c = Clock::default();
        c.set(Us::from_secs(10), 0);
        assert_eq!(c.now(5_000_000_000), Us::from_secs(10));
        c.start(1_000_000_000, false);
        assert_eq!(c.now(2_000_000_000), Us::from_secs(11));
        assert_eq!(c.due_ns(Us::from_secs(12)), Some(3_000_000_000));
        // Audio says it is 8 ms behind: the clock moves an eighth of the way.
        let fix = c.sync_audio(Us::from_ms(10_992), 2_000_000_000).unwrap();
        assert_eq!(fix, Us::from_ms(-8));
        assert_eq!(c.now(2_000_000_000), Us::from_ms(10_999));
        // A jump is followed at once.
        c.sync_audio(Us::from_ms(10_600), 2_100_000_000);
        assert_eq!(c.now(2_100_000_000), Us::from_ms(10_600));
        c.stop(3_000_000_000);
        assert_eq!(c.now(9_000_000_000), Us::from_ms(11_500));
        assert_eq!(c.due_ns(Us::ZERO), None);
    }

    #[test]
    fn waits_for_audio() {
        let c = Clock::default();
        c.set(Us::from_secs(5), 0);
        c.start(0, true);
        assert_eq!(c.now(1_000_000_000), Us::from_secs(5));
        c.sync_audio(Us::from_secs(5), 1_000_000_000);
        assert_eq!(c.now(2_000_000_000), Us::from_secs(6));
    }

    #[test]
    fn a_report_from_before_a_pause_is_ignored() {
        let c = Clock::default();
        c.set(Us::from_secs(600), 0);
        c.start(0, true);
        c.sync_audio(Us::from_secs(600), 0);
        c.stop(1_000_000_000);
        // A minute's pause; then the TV repeats its last report from before it.
        c.start(61_000_000_000, true);
        assert_eq!(c.sync_audio(Us::from_secs(601), 1_000_000_000), None);
        assert_eq!(c.now(61_500_000_000), Us::from_secs(601));
        c.sync_audio(Us::from_secs(601), 61_100_000_000);
        assert_eq!(c.now(61_600_000_000), Us::from_ms(601_500));
    }

    #[test]
    fn a_report_is_taken_once() {
        let c = Clock::default();
        c.set(Us::ZERO, 0);
        c.start(0, false);
        // 8 ms behind, reported once and then read again and again before the next report.
        assert!(c.sync_audio(Us::from_ms(992), 1_000_000_000).is_some());
        for _ in 0..20 {
            assert_eq!(c.sync_audio(Us::from_ms(992), 1_000_000_000), None);
        }
        assert_eq!(c.now(1_000_000_000), Us::from_ms(999));
    }

    #[test]
    fn smooths_stepped_reports() {
        // Audio heard exactly in step with system time, but reported in 20 ms steps.
        let c = Clock::default();
        c.set(Us::ZERO, 0);
        c.start(0, true);
        c.sync_audio(Us::ZERO, 0);
        let (mut prev, mut wobble) = (0i64, 0i64);
        for ms in (5..3000).step_by(5) {
            let now = ms * 1_000_000;
            let heard = Us::from_ms(ms - ms % 20);
            c.sync_audio(heard, now);
            let off = (c.now(now) - Us::from_ms(ms)).0;
            if ms > 500 {
                wobble = wobble.max((off - prev).abs());
            }
            prev = off;
        }
        // Snapping would jump 15 ms between frames; smoothed, the clock barely moves.
        assert!(wobble < 3_000, "wobble {wobble} us");
    }

    #[test]
    fn single_spike_is_damped_while_confirmed_or_large_jumps_snap() {
        let ms = 1_000_000i64;
        let c = Clock::default();
        c.set(Us::from_secs(10), 0);
        c.start(0, false);

        // A single +60 ms AudioTimestamp glitch is damped softly instead of hard-snapping.
        c.sync_audio(Us::from_ms(11_060), 1000 * ms);
        assert_eq!(c.now(1000 * ms), Us::from_ms(11_004));

        // Returning to normal clears the pending outlier state.
        c.sync_audio(Us::from_ms(11_020), 1020 * ms);
        assert!((c.now(1020 * ms) - Us::from_ms(11_024)).0.abs() <= 1_000);

        // Opposite-direction spikes (+60 ms then -60 ms) do not confirm a snap either.
        let before = c.now(1100 * ms);
        c.sync_audio(before + Us::from_ms(60), 1100 * ms);
        assert_eq!(c.now(1100 * ms), before + OUTLIER_STEP);
        let at_1120 = c.now(1120 * ms);
        c.sync_audio(at_1120 - Us::from_ms(60), 1120 * ms);
        assert_eq!(c.now(1120 * ms), at_1120 - OUTLIER_STEP);

        // Two consecutive +60 ms jumps in the same direction snap cleanly on the second report.
        c.set(Us::from_secs(20), 2000 * ms);
        c.start(2000 * ms, false);
        c.sync_audio(Us::from_ms(20_160), 2100 * ms);
        assert_eq!(c.now(2100 * ms), Us::from_ms(20_104));
        c.sync_audio(Us::from_ms(20_180), 2120 * ms);
        assert_eq!(c.now(2120 * ms), Us::from_ms(20_180));

        // A 200 ms jump (> HARD_SNAP) snaps immediately on the first report.
        c.sync_audio(Us::from_ms(20_400), 2140 * ms);
        assert_eq!(c.now(2140 * ms), Us::from_ms(20_400));
    }
}
