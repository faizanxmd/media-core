//! Going to another place: skips, seeks from the buffer or the file, and dragging the bar.

use super::{set_phase, Ctl, StartKind};
use crate::player::loader::Primed;
use crate::player::state::{lock, SeekTarget};
use crate::player::{Phase, SeekMode};
use shared::time::Us;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// A time to start or seek to, inside the film.
pub(in crate::player) fn clamp(to: Us, duration: Option<Us>) -> Us {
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

impl Ctl {
    /// A keyframe seek lands on the keyframe before the target. Skipping forward inside a long
    /// group of pictures (x264's default is over 10 s) that would be at or behind where we are:
    /// the skip would go nowhere, over and over. Those seeks go exact instead.
    pub(super) fn mode_for(&self, to: Us, mode: SeekMode) -> SeekMode {
        let at = self.position();
        let i = self.keyframes.partition_point(|&k| k <= to);
        match (mode, i.checked_sub(1).map(|i| self.keyframes[i])) {
            (SeekMode::Keyframe, Some(kf)) if to > at && kf <= at => SeekMode::Exact,
            _ => mode,
        }
    }

    /// A ±skip from where the film is (a remote's tap): onto a keyframe near the target when
    /// there is one (`skip_target`), from the queues when they hold it, else from the file.
    pub(super) fn skip(&mut self, delta: Us) {
        let at = self.position();
        let (to, mode) = skip_target(&self.keyframes, at, delta, self.info.duration);
        self.go(&format!("skip {delta}"), to, mode);
    }

    /// The app wants another place: from the buffer if it can, else the file.
    pub(super) fn go(&mut self, how: &str, to: Us, mode: SeekMode) {
        self.seek_at = Instant::now();
        // A new place: its network luck starts afresh.
        self.rebuffers = 0;
        self.resumed_at = None;
        let loaded = self.seek_in_buffer(to, mode);
        let from = if loaded {
            "in the buffer"
        } else {
            "from the file"
        };
        self.core.log(&format!("{how} to {to} ({mode:?}): {from}"));
        if !loaded {
            self.seek(to, mode);
            self.start_kind = StartKind::FileNavigation;
        }
    }

    pub(super) fn clamp(&self, to: Us) -> Us {
        clamp(to, self.info.duration)
    }

    /// One step of a drag: the keyframe at or before `to`, on screen, alone. The clock
    /// stands at `to`; the sound pauses at the first step and holds until the drag ends.
    pub(super) fn scrub(&mut self, to: Us) {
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

    pub(super) fn dispatch_scrub(&mut self, to: Us, first: bool) {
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
        self.empty_queues();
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
    pub(super) fn scrub_shown(&mut self, pts: Us) {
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
    pub(super) fn seek_in_buffer(&mut self, to: Us, mode: SeekMode) -> bool {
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
        self.aim(to, mode, Some(kf));
        self.core.gen.store(new, Ordering::Release);
        self.end_scrub();
        self.loader.regen(new);
        self.load_from(to, mode);
        true
    }

    /// The clock stands at `to`, and the lanes may ask where to begin.
    fn aim(&self, to: Us, mode: SeekMode, keyframe: Option<Us>) {
        self.core.audio_run.store(false, Ordering::Release);
        self.core.clock.set(to, self.core.now_ns());
        self.core.set_seek(SeekTarget {
            gen: self.gen,
            to,
            mode,
            keyframe,
        });
    }

    /// Nothing loaded is wanted any more: the lanes start on the new generation.
    fn empty_queues(&self) {
        let queues = [&self.core.video, &self.core.audio, &self.core.subs];
        queues.iter().for_each(|q| q.reset(self.gen));
        lock(&self.core.cues).seeked();
        self.core.gen.store(self.gen, Ordering::Release);
    }

    /// The one way the pipeline restarts from the file.
    pub(super) fn seek(&mut self, to: Us, mode: SeekMode) {
        self.seek_from(to, mode, None)
    }

    /// `seek`, or with `primed` the seek a head start already made (its packets go straight to
    /// the queues and the loader reads on from there).
    pub(super) fn seek_from(&mut self, to: Us, mode: SeekMode, primed: Option<Primed>) {
        let to = self.clamp(to);
        self.gen += 1;
        let gen = self.gen;
        self.stream = gen;
        self.aim(to, mode, None);
        self.empty_queues();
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
        self.loader_ended = false;
        self.load_from(to, mode);
    }

    /// Everything known of the old place is over: waits for picture and sound at the new one.
    fn load_from(&mut self, to: Us, mode: SeekMode) {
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
}
