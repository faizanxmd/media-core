//! What happens as time goes by: the clock, waiting for the network, the end of the film, and
//! what the app and the source are told meanwhile.

use super::{set_phase, Ctl, StartKind};
use crate::player::state::lock;
use crate::player::{clock, Event, Options, Phase, SeekMode};
use shared::time::Us;
use std::sync::atomic::Ordering;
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
/// What a heavy scene further on asks for is waited for up to this part of what may be loaded
/// ahead: more might never come.
const MOST_OF_BUFFER: f64 = 0.75;
/// And never past this much: who has it plays on, whatever comes later.
const PLENTY: Us = Us::from_secs(10);
/// What is on screen is told this often.
const TELL_EVERY: Duration = Duration::from_secs(1);
/// With the network failing and nothing left to play, give up after this long.
const GIVE_UP: Duration = Duration::from_secs(20);
/// But a film that was playing waits this long: a home router takes up to three minutes to
/// restart, and the film then goes on from where it stopped.
const GIVE_UP_MID_FILM: Duration = Duration::from_secs(300);
/// With the file gone, a seek that can't be served from what is loaded fails after this.
const DEAD_WAIT: Duration = Duration::from_secs(1);
/// A film too heavy for the network is said to be once it was waited for this long.
const SAY_HEAVY: Duration = Duration::from_secs(1);
/// Running dry again within this long of the last resume counts as the same bad patch.
const REBUFFER_WINDOW: Duration = Duration::from_secs(60);

/// How long a failing network is waited for with nothing left to play.
fn patience(was_playing: bool) -> Duration {
    if was_playing {
        GIVE_UP_MID_FILM
    } else {
        GIVE_UP
    }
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

/// The most film a heavy scene further on is waited for.
fn most_waited_for(buffer_ahead: Us) -> Us {
    Us((buffer_ahead.0 as f64 * MOST_OF_BUFFER) as i64).min(PLENTY)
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

impl Ctl {
    pub(super) fn enter(&mut self, p: Phase) {
        if p == Phase::Buffering {
            self.dry_since = Instant::now();
            self.coming = None;
        } else {
            self.show_trouble(self.trouble_shown, false);
            self.show_heavy(false);
        }
        self.phase = p;
        set_phase(&self.core, p);
    }

    pub(super) fn start_clock(&mut self) {
        let now = self.core.now_ns();
        self.core
            .clock
            .start(now, self.has_audio() && !self.audio_absent);
        self.core.audio_run.store(true, Ordering::Release);
        self.started_at = Some(Instant::now());
    }

    pub(super) fn stop_clock(&mut self) {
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

    /// Playing on from here won't run dry at the next heavy scene, as far as anyone can tell.
    fn will_last(&self) -> bool {
        let src = lock(&self.core.source).clone();
        let Some(need) = src.and_then(|src| src.reserve(self.start_at())) else {
            return true;
        };
        self.ahead() >= need.min(most_waited_for(self.core.opts.buffer_ahead))
    }

    pub(super) fn show_trouble(&mut self, trouble: bool, film_late: bool) {
        if (self.trouble_shown, self.late_shown) != (trouble, film_late) {
            (self.trouble_shown, self.late_shown) = (trouble, film_late);
            self.tell_network();
        }
    }

    fn show_heavy(&mut self, too_heavy: bool) {
        if self.heavy_shown != too_heavy {
            self.heavy_shown = too_heavy;
            self.tell_network();
        }
    }

    fn tell_network(&self) {
        self.core.emit(Event::Network {
            trouble: self.trouble_shown,
            film_late: self.late_shown,
            // While the film doesn't come at all, its weight isn't why.
            too_heavy: self.heavy_shown && !self.trouble_shown && !self.late_shown,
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

    pub(super) fn tick(&mut self) {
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
                    || self.core.buffer_full()
                    || self.ahead() >= need && self.will_last();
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
                    if self.core.clock.mode() == clock::Mode::AwaitingAudio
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
            if dry > patience(self.first_frame_done) {
                let e = self.trouble.take().unwrap();
                self.fail(e);
            }
        } else {
            let src = lock(&self.core.source).clone();
            let late = src.as_ref().is_some_and(|s| s.waits_upstream());
            // Once said, it stands until the film goes on.
            let heavy = self.heavy_shown
                || dry >= SAY_HEAVY && src.is_some_and(|s| s.too_heavy(self.start_at()));
            self.show_trouble(self.trouble_shown, late);
            self.show_heavy(heavy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: f64) -> Us {
        Us((x * 1e6) as i64)
    }

    #[test]
    fn a_film_that_was_playing_waits_for_a_router_to_restart() {
        assert!(patience(true) > Duration::from_secs(180));
        assert_eq!(patience(false), GIVE_UP);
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
    fn plenty_in_hand_is_never_held_back() {
        assert_eq!(most_waited_for(Us::from_secs(40)), PLENTY);
        assert_eq!(most_waited_for(Us::from_secs(8)), Us::from_secs(6));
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
