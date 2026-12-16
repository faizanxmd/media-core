//! The video lane: feeds the decoder in file order and hands each decoded frame to the screen
//! at the exact moment the clock says it is due.
//!
//! Frames are released about two refreshes early with their due time attached
//! (`releaseOutputBufferAtTime`), so the display composes them on the right vsync and the
//! lane's own timing jitter never shows. Late frames are dropped one by one, never "to the next
//! keyframe": a short hiccup costs a few frames, not seconds of picture.

use super::core::{Core, HwToken, Msg};
use super::queue::Pop;
use super::select::VideoSetup;
use super::Event;
use crate::error::{Error, Result};
use crate::media::{Kind, Packet};
use crate::platform::{VideoDecoder, VideoOut};
use crate::time::Us;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A frame later than this is dropped instead of shown.
const DROP_LATE: Us = Us::from_ms(45);
/// Never drop more than this many in a row: a late picture beats a frozen one.
const MAX_DROPS_IN_ROW: u32 = 6;
/// Decoded frames waiting to be shown; kept small (1 ready to release + 1 queued next) so
/// Android TV 4K 10-bit hardware decoders keep their output buffer pool during high-motion scenes.
const MAX_HELD: usize = 2;
/// Input waiting and nothing out of the decoder for this long: stalled.
const STALL: Duration = Duration::from_millis(2500);
/// Normal playback PTS step range for release-time cadence stabilization (1 ms ..= 120 ms).
const PACE_MIN_US: i64 = 1_000;
const PACE_MAX_US: i64 = 120_000;

/// Stabilizes scheduled display times against small audio-clock wobble so 23.976 fps frames
/// do not bounce across 60 Hz vsync edges. When the PTS step from the previous shown frame is
/// normal playback and `due` stays within half a vsync of `prev_at + dt`, blend gently toward
/// `due`; larger shifts (clock snap, resume from pause, post-drop jump) follow `due` directly.
fn pace_release_ns(
    last_release: &mut Option<(Us, i64)>,
    pts: Us,
    due: i64,
    now: i64,
    vsync: i64,
) -> i64 {
    let target = match *last_release {
        Some((prev_pts, prev_at)) => {
            let dt_us = (pts - prev_pts).0;
            if (PACE_MIN_US..=PACE_MAX_US).contains(&dt_us) {
                let pred = prev_at.saturating_add(dt_us * 1000);
                let diff = due.saturating_sub(pred);
                if diff.abs() <= vsync / 2 {
                    pred + diff / 4
                } else {
                    due
                }
            } else {
                due
            }
        }
        None => due,
    };
    let at = target.max(now);
    *last_release = Some((pts, at));
    at
}

struct Lane {
    core: Arc<Core>,
    s: VideoSetup,
    aspect: f32,
    gen: u64,
    keep_from: Option<Us>,
    waiting_key: bool,
    pending: Option<Arc<Packet>>,
    /// Reusable buffer for filtered packets (avoids per-frame heap allocation on 4K streams).
    scratch: Vec<u8>,
    held: VecDeque<(usize, Us)>,
    ready_sent: bool,
    input_ended: bool,
    /// The decoder gave its last picture; the lane has ended once those held are shown too.
    decoder_ended: bool,
    end_sent: bool,
    drops_in_row: u32,
    last_out_ns: i64,
    stall_sent: bool,
    lateness_sum: f64,
    lateness_n: u32,
    /// The picture size last told to the app.
    size: (u32, u32),
    /// Last clock-paced frame's `(pts, release_at_ns)` for vsync cadence stabilization.
    last_release: Option<(Us, i64)>,
    /// When failed decoders were replaced, recently.
    replaced: Vec<Instant>,
}

pub(super) fn run(core: Arc<Core>, setup: VideoSetup, aspect: f32, _hw: HwToken) {
    let now = core.now_ns();
    let mut lane = Lane {
        core,
        s: setup,
        aspect,
        gen: 0,
        keep_from: None,
        waiting_key: true,
        pending: None,
        scratch: Vec::new(),
        held: VecDeque::new(),
        ready_sent: false,
        input_ended: false,
        decoder_ended: false,
        end_sent: false,
        drops_in_row: 0,
        last_out_ns: now,
        stall_sent: false,
        lateness_sum: 0.0,
        lateness_n: 0,
        size: (0, 0),
        last_release: None,
        replaced: Vec::new(),
    };
    while !lane.core.stopping() {
        if let Err(e) = lane.step() {
            // A codec error mid-film: a new decoder, and control restarts the pipeline where
            // it is, as ExoPlayer recovers from a codec error. Repeated, it's the end.
            match lane.replace_decoder(e) {
                Ok(()) => lane.core.send(Msg::Repaired {
                    kind: Kind::Video,
                    gen: lane.gen,
                }),
                Err(error) => lane.core.send(Msg::LaneError {
                    kind: Kind::Video,
                    gen: lane.gen,
                    error,
                }),
            }
            // Wait for control to seek (new generation) before trying again.
            let g = lane.gen;
            while lane.core.gen() == g && !lane.core.stopping() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Stands in while a failed decoder is replaced.
struct Gone;

impl VideoDecoder for Gone {
    fn name(&self) -> String {
        String::new()
    }
    fn queue(&mut self, _: &[u8], _: Us, _: bool) -> Result<bool> {
        Err(Error::platform("no video decoder"))
    }
    fn queue_end(&mut self) -> Result<bool> {
        Err(Error::platform("no video decoder"))
    }
    fn dequeue(&mut self, _: Duration) -> Result<Option<VideoOut>> {
        Err(Error::platform("no video decoder"))
    }
    fn release(&mut self, _: usize, _: Option<i64>) -> Result<()> {
        Err(Error::platform("no video decoder"))
    }
    fn flush(&mut self) -> Result<()> {
        Err(Error::platform("no video decoder"))
    }
}

/// Failed decoders are replaced at most this many times in `REPLACE_WINDOW`.
const MAX_REPLACED: usize = 3;
const REPLACE_WINDOW: Duration = Duration::from_secs(30);

impl Lane {
    /// Swaps a failed decoder for a new one; the error back when that's not to be.
    fn replace_decoder(&mut self, e: Error) -> Result<()> {
        let now = Instant::now();
        self.replaced
            .retain(|t| now.duration_since(*t) <= REPLACE_WINDOW);
        // Closing: the surface may be gone, so no new decoder may draw on it.
        if self.replaced.len() >= MAX_REPLACED
            || matches!(e, Error::Cancelled)
            || !self.core.hw_open()
        {
            return Err(e);
        }
        self.replaced.push(now);
        self.core
            .log(&format!("video decoder failed ({e}): making a new one"));
        // The old one goes first: a TV may have only one hardware decoder for 4K.
        self.held.clear();
        self.pending = None;
        self.last_release = None;
        self.s.decoder = Box::new(Gone);
        self.s.decoder = self
            .core
            .platform
            .video_decoder(&self.s.cfg)
            .ok_or_else(|| Error::platform(format!("no new decoder after: {e}")))?;
        self.core.stats().video_decoder = self.s.decoder.name();
        Ok(())
    }

    fn reset(&mut self, gen: u64) -> Result<()> {
        // First: whatever fails below fails for this generation, and waits for the next one
        // instead of being tried again at once.
        self.gen = gen;
        self.held.clear();
        self.keep_from = None;
        self.waiting_key = true;
        self.pending = None;
        self.ready_sent = false;
        self.input_ended = false;
        self.decoder_ended = false;
        self.end_sent = false;
        self.drops_in_row = 0;
        self.last_release = None;
        self.last_out_ns = self.core.now_ns();
        self.stall_sent = false;
        // A decoder that froze again after a flush gets replaced instead.
        if self.core.replace_video.swap(false, Ordering::AcqRel) {
            return self.replace_decoder(Error::platform("the decoder stopped making pictures"));
        }
        self.s.decoder.flush()
    }

    fn step(&mut self) -> Result<()> {
        let g = self.core.gen();
        if g != self.gen {
            self.reset(g)?;
        }
        let fed = self.feed()?;
        let got = self.drain()?;
        let shown = self.release()?;
        if self.decoder_ended && self.held.is_empty() && !self.end_sent {
            self.end_sent = true;
            self.core.send(Msg::LaneEnded {
                kind: Kind::Video,
                gen: self.gen,
            });
        }
        self.watch();
        if !fed && !got && !shown {
            // Nothing to do: wait a little (input or output will come).
            let wait = if self.held.is_empty() { 4 } else { 2 };
            std::thread::sleep(Duration::from_millis(wait));
        }
        Ok(())
    }

    /// Hands queued packets to the decoder until it is full. True if anything moved.
    fn feed(&mut self) -> Result<bool> {
        let mut moved = false;
        for _ in 0..8 {
            // `pending` already went through the filters; fresh packets go through them once.
            let p = match self.pending.take() {
                Some(p) => p,
                None => {
                    let p = match self.core.video.pop(self.gen, Duration::ZERO) {
                        Pop::Packet(p) => p,
                        Pop::Ended => {
                            if !self.input_ended && self.s.decoder.queue_end()? {
                                self.input_ended = true;
                            }
                            return Ok(moved);
                        }
                        Pop::Empty | Pop::Stale => return Ok(moved),
                    };
                    if self.keep_from.is_none() {
                        self.keep_from = self.core.keep_from(self.gen);
                    }
                    if self.waiting_key && !p.key {
                        continue;
                    }
                    self.waiting_key = false;
                    let p = if self.s.filters.is_empty() {
                        p
                    } else {
                        let mut owned = match Arc::try_unwrap(p) {
                            Ok(owned) => owned,
                            Err(shared) => {
                                // Reuse `scratch` capacity so high-bitrate 4K frames don't
                                // allocate/free a fresh buffer on every frame.
                                let mut buf = std::mem::take(&mut self.scratch);
                                buf.clear();
                                buf.extend_from_slice(&shared.data);
                                Packet {
                                    track: shared.track,
                                    pts: shared.pts,
                                    dts: shared.dts,
                                    duration: shared.duration,
                                    key: shared.key,
                                    data: buf,
                                    pos: shared.pos,
                                }
                            }
                        };
                        // A damaged packet is skipped up to the next keyframe, not the end of playback.
                        if self
                            .s
                            .filters
                            .iter_mut()
                            .try_for_each(|f| f.apply(&mut owned))
                            .is_err()
                        {
                            self.scratch = owned.data;
                            self.core.stats().frames_skipped += 1;
                            self.waiting_key = true;
                            continue;
                        }
                        Arc::new(owned)
                    };
                    // On the way to an exact target, pictures nothing refers to need not be decoded.
                    if let (Some(k), Some(r)) = (self.keep_from, self.s.refs) {
                        if p.pts < k && !p.key && r.droppable(&p.data) {
                            if let Ok(owned) = Arc::try_unwrap(p) {
                                self.scratch = owned.data;
                            }
                            self.core.stats().frames_skipped += 1;
                            continue;
                        }
                    }
                    p
                }
            };
            if self.s.decoder.queue(&p.data, p.pts, p.key)? {
                if !self.s.filters.is_empty() {
                    if let Ok(owned) = Arc::try_unwrap(p) {
                        self.scratch = owned.data;
                    }
                }
                moved = true;
            } else {
                self.pending = Some(p);
                return Ok(moved);
            }
        }
        Ok(moved)
    }

    /// Takes decoded frames out. True if anything came.
    fn drain(&mut self) -> Result<bool> {
        let mut got = false;
        while self.held.len() < MAX_HELD {
            let wait = if got || !self.held.is_empty() {
                Duration::ZERO
            } else {
                Duration::from_millis(2)
            };
            match self.s.decoder.dequeue(wait)? {
                None => break,
                Some(VideoOut::Frame { index, pts }) => {
                    got = true;
                    self.last_out_ns = self.core.now_ns();
                    if self.keep_from.is_some_and(|k| pts < k) {
                        // Decoded only to reach the target: never shown.
                        self.s.decoder.release(index, None)?;
                        self.core.stats().frames_skipped += 1;
                        continue;
                    }
                    self.held.push_back((index, pts));
                }
                // Some decoders repeat the format (MediaTek: about every second); only a real
                // change is news to the app.
                Some(VideoOut::Format { width, height }) if self.size != (width, height) => {
                    self.size = (width, height);
                    {
                        let mut st = self.core.stats();
                        st.width = width;
                        st.height = height;
                    }
                    self.core.emit(Event::VideoSize {
                        width,
                        height,
                        aspect: self.aspect,
                    });
                }
                Some(VideoOut::Format { .. }) => {}
                Some(VideoOut::End) => {
                    self.decoder_ended = true;
                    break;
                }
            }
        }
        Ok(got)
    }

    /// Releases frames that are due. True if any went out.
    fn release(&mut self) -> Result<bool> {
        let mut any = false;
        let vsync = self.core.platform.vsync().as_nanos() as i64;
        while let Some(&(index, pts)) = self.held.front() {
            let now = self.core.now_ns();
            if !self.ready_sent {
                // The first picture after a seek shows at once, playing or paused.
                self.held.pop_front();
                self.s.decoder.release(index, Some(now))?;
                self.ready_sent = true;
                self.core.stats().frames_shown += 1;
                self.core.send(Msg::VideoReady { gen: self.gen, pts });
                any = true;
                continue;
            }
            let Some(due) = self.core.clock.due_ns(pts) else {
                break;
            };
            if due - now > 2 * vsync {
                break; // not yet
            }
            self.held.pop_front();
            any = true;
            let late = Us((now - due) / 1000);
            if late > DROP_LATE && self.drops_in_row < MAX_DROPS_IN_ROW {
                self.s.decoder.release(index, None)?;
                self.drops_in_row += 1;
                self.core.stats().frames_dropped += 1;
                continue;
            }
            self.drops_in_row = 0;
            let at = pace_release_ns(&mut self.last_release, pts, due, now, vsync);
            self.s.decoder.release(index, Some(at))?;
            self.lateness_sum += late.0 as f64 / 1000.0;
            self.lateness_n += 1;
            let mut st = self.core.stats();
            st.frames_shown += 1;
            if self.lateness_n >= 48 {
                st.avg_lateness_ms = (self.lateness_sum / self.lateness_n as f64) as f32;
                self.lateness_sum = 0.0;
                self.lateness_n = 0;
            }
        }
        Ok(any)
    }

    /// Reports a decoder that has gone quiet while it should be producing: while playing, and
    /// while working towards the first picture after a seek (where MediaTek decoders have been
    /// seen to freeze). Not while paused with a picture up.
    fn watch(&mut self) {
        let active = self.core.clock.running() || !self.ready_sent;
        if !active {
            self.last_out_ns = self.core.now_ns();
        }
        if self.stall_sent || self.input_ended || !active {
            return;
        }
        let starving =
            self.held.is_empty() && (self.pending.is_some() || !self.core.video.is_empty());
        let quiet = self.core.now_ns() - self.last_out_ns > STALL.as_nanos() as i64;
        if starving && quiet {
            self.stall_sent = true;
            self.core.stats().video_stalls += 1;
            self.core.send(Msg::VideoStall { gen: self.gen });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_smooths_small_clock_wobble() {
        let vsync = 16_666_667i64; // 60 Hz
        let frame_us = 41_708i64; // 23.976 fps
        let frame_ns = frame_us * 1000;
        let base_ns = 1_000_000_000i64;
        let mut last = None;

        // First frame establishes the anchor at its due time.
        let mut prev_at = pace_release_ns(&mut last, Us::ZERO, base_ns, base_ns - 2 * vsync, vsync);
        assert_eq!(prev_at, base_ns);

        // Alternate ±3 ms audio-clock wobble on every frame: release intervals stay tightly paced
        // instead of swinging ±6 ms across 60 Hz vsync boundaries.
        let mut max_step_err = 0i64;
        for i in 1..=20i64 {
            let pts = Us(i * frame_us);
            let wobble = if i % 2 == 0 { -3_000_000 } else { 3_000_000 };
            let true_due = base_ns + i * frame_ns;
            let due = true_due + wobble;
            let now = due - 2 * vsync;
            let at = pace_release_ns(&mut last, pts, due, now, vsync);
            max_step_err = max_step_err.max((at - prev_at - frame_ns).abs());
            prev_at = at;
        }
        assert!(
            max_step_err < 1_500_000,
            "step jitter should stay well below raw ±3 ms wobble, got {max_step_err} ns"
        );
    }

    #[test]
    fn pacer_follows_real_shifts_abnormal_steps_and_never_schedules_in_past() {
        let vsync = 16_666_667i64;
        let frame_us = 41_708i64;
        let frame_ns = frame_us * 1000;
        let base_ns = 1_000_000_000i64;
        let mut last = None;

        let at0 = pace_release_ns(&mut last, Us::ZERO, base_ns, base_ns - 2 * vsync, vsync);
        assert_eq!(at0, base_ns);

        // Shift larger than vsync / 2 (20 ms, e.g. clock snap or resume): follows `due` directly.
        let jumped_due = base_ns + frame_ns + 20_000_000;
        let at1 = pace_release_ns(
            &mut last,
            Us(frame_us),
            jumped_due,
            jumped_due - 2 * vsync,
            vsync,
        );
        assert_eq!(at1, jumped_due);

        // Abnormal PTS jump (> 120 ms, e.g. after dropping several frames): follows `due` directly.
        let far_pts = Us(frame_us + 200_000);
        let far_due = jumped_due + 200_000_000 + 2_000_000;
        let at2 = pace_release_ns(&mut last, far_pts, far_due, far_due - 2 * vsync, vsync);
        assert_eq!(at2, far_due);

        // Late frame (`due < now`): clamped to `now`.
        let late_pts = Us(far_pts.0 + frame_us);
        let late_due = at2 + frame_ns;
        let late_now = late_due + 10_000_000;
        let at3 = pace_release_ns(&mut last, late_pts, late_due, late_now, vsync);
        assert_eq!(at3, late_now);
    }
}
