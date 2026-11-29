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

#[derive(Debug)]
struct State {
    mode: Mode,
    /// Media time at monotonic `at_ns`.
    media: Us,
    at_ns: i64,
    /// True while the anchor comes from the audio hardware.
    from_audio: bool,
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
    }

    /// Jumps to `media` and stops there (a seek).
    pub fn set(&self, media: Us, now_ns: i64) {
        let mut s = self.lock();
        *s = State {
            mode: Mode::Stopped,
            media,
            at_ns: now_ns,
            from_audio: false,
        };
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
    /// running one on the audio's time. Ignored while stopped (the report is stale).
    /// Returns the correction applied, for stats.
    pub fn sync_audio(&self, media: Us, at_ns: i64) -> Option<Us> {
        let mut s = self.lock();
        match s.mode {
            Mode::Stopped => None,
            Mode::AwaitingAudio => {
                s.mode = Mode::Running;
                s.media = media;
                s.at_ns = at_ns;
                s.from_audio = true;
                Some(Us::ZERO)
            }
            Mode::Running => {
                let ours = s.media + Us((at_ns - s.at_ns) / 1000);
                s.media = media;
                s.at_ns = at_ns;
                s.from_audio = true;
                Some(media - ours)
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
    fn runs_stops_and_follows_audio() {
        let c = Clock::default();
        c.set(Us::from_secs(10), 0);
        assert_eq!(c.now(5_000_000_000), Us::from_secs(10));
        c.start(1_000_000_000, false);
        assert_eq!(c.now(2_000_000_000), Us::from_secs(11));
        assert_eq!(c.due_ns(Us::from_secs(12)), Some(3_000_000_000));
        // Audio says it is 1 ms behind: the clock moves to the audio's time.
        let fix = c.sync_audio(Us::from_ms(10_999), 2_000_000_000).unwrap();
        assert_eq!(fix, Us::from_ms(-1));
        c.stop(3_000_000_000);
        assert_eq!(c.now(9_000_000_000), Us::from_ms(11_999));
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
}
