//! The video lane: feeds the decoder in file order and hands each decoded frame to the screen
//! at the exact moment the clock says it is due.
//!
//! Frames are released a little ahead (`release_lead_ns`: two refreshes, at least 30 ms, plus
//! 10 ms of slack) with their due time attached (`releaseOutputBufferAtTime`), so the display
//! composes them on the right vsync and the lane's own timing jitter never shows. When the device
//! samples its vsync, that time is snapped to the vsync grid as ExoPlayer does. Late frames are
//! dropped one by one, never "to the next keyframe": a short hiccup costs a few frames, not
//! seconds of picture.

use super::core::{Core, HwToken, Msg};
use super::queue::Pop;
use super::select::VideoSetup;
use super::Event;
use crate::codec::nal;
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
/// Release lead: at least this, and two refreshes when that is more ...
const LEAD_MIN_NS: i64 = 30_000_000;
/// ... plus this, for the lane's own scheduling jitter ...
const LEAD_SLACK_NS: i64 = 10_000_000;
/// ... and never more than this (a 24 Hz mode's two refreshes are 83 ms).
const LEAD_MAX_NS: i64 = 100_000_000;
/// Snapped frames are queued this share of a refresh before their vsync (ExoPlayer's
/// VSYNC_OFFSET_PERCENTAGE), so the compositor latches them for exactly that one.
const VSYNC_OFFSET_PERCENT: i64 = 80;

/// How long before its due time a frame is handed to the decoder for display.
fn release_lead_ns(vsync: i64) -> i64 {
    (2 * vsync.max(0))
        .max(LEAD_MIN_NS)
        .saturating_add(LEAD_SLACK_NS)
        .min(LEAD_MAX_NS)
}

/// The vsync nearest `at` on the grid through `anchor` (every `vsync` ns), less
/// `VSYNC_OFFSET_PERCENT` of a refresh: the time to give `releaseOutputBufferAtTime` so the
/// frame shows on that vsync, not one either side of it.
fn snap_to_vsync(at: i64, anchor: i64, vsync: i64) -> i64 {
    if vsync <= 0 {
        return at;
    }
    let before = anchor.saturating_add(at.saturating_sub(anchor).div_euclid(vsync) * vsync);
    let after = before.saturating_add(vsync);
    let closest = if at - before < after - at {
        before
    } else {
        after
    };
    closest - vsync * VSYNC_OFFSET_PERCENT / 100
}

/// The release time for a paced frame: on the vsync grid when the device gives one, never in
/// the past.
fn release_time_ns(paced: i64, anchor: Option<i64>, vsync: i64, now: i64) -> i64 {
    match anchor {
        Some(a) if vsync > 0 => snap_to_vsync(paced, a, vsync).max(now),
        _ => paced,
    }
}

/// Stabilizes scheduled display times against small audio-clock wobble so 23.976 fps frames
/// do not bounce across 60 Hz vsync edges. When the PTS step from the previous shown frame is
/// normal playback and `due` stays within half a vsync of `prev_at + dt`, blend gently toward
/// `due`; larger shifts (clock snap, resume from pause, post-drop jump) follow `due` directly.
///
/// While the clock glides onto new sound (`gliding`) `due` itself moves smoothly; blending
/// would lag it and then snap back every few frames, so it is followed as it is and the pacer
/// starts afresh once the glide ends.
fn pace_release_ns(
    last_release: &mut Option<(Us, i64)>,
    pts: Us,
    due: i64,
    now: i64,
    vsync: i64,
    gliding: bool,
) -> i64 {
    if gliding {
        *last_release = None;
        return due.max(now);
    }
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
    /// Packets the filters couldn't read this generation (only the first is logged).
    bad_packets: u32,
    /// The first keyframe has been looked at for in-band HDR10 metadata (or needn't be).
    sei_checked: bool,
}

/// HEVC PQ (or unmarked) video made without mastering data: its first keyframe's prefix SEI may
/// carry it.
fn wants_sei_hdr(cfg: &crate::codec::DecoderConfig) -> bool {
    cfg.mime == "video/hevc"
        && cfg
            .video
            .as_ref()
            .is_some_and(|v| v.hdr.is_none() && matches!(v.color.transfer, 0 | 2 | 16))
}

pub(super) fn run(core: Arc<Core>, setup: VideoSetup, aspect: f32, _hw: HwToken) {
    // Frames must go out on time even while the device is busy (downloads, the UI).
    core.platform.boost_thread();
    let now = core.now_ns();
    let sei_checked = !wants_sei_hdr(&setup.cfg);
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
        bad_packets: 0,
        sei_checked,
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
                Err(error) => {
                    lane.core.diag.fault("video_decoder");
                    lane.core.send(Msg::LaneError {
                        kind: Kind::Video,
                        gen: lane.gen,
                        error,
                    })
                }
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
            || self.core.stopping()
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
        self.bad_packets = 0;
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
                        // Skipping on to a keyframe is no stall: the decoder isn't being fed.
                        self.last_out_ns = self.core.now_ns();
                        continue;
                    }
                    let was_waiting = std::mem::replace(&mut self.waiting_key, false);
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
                        // A packet the filters can't read is dropped on its own: the decoder
                        // conceals one missing picture, while waiting for the next keyframe
                        // could freeze a long-GOP film for seconds. Only the keyframe a seek
                        // waited for is waited for again (nothing before it to build on).
                        if let Err(e) = self
                            .s
                            .filters
                            .iter_mut()
                            .try_for_each(|f| f.apply(&mut owned))
                        {
                            self.bad_packets += 1;
                            if self.bad_packets == 1 {
                                self.core.log(&format!(
                                    "video: dropped an unreadable packet at {} ({e})",
                                    owned.pts
                                ));
                            }
                            self.scratch = owned.data;
                            self.core.stats().frames_skipped += 1;
                            self.waiting_key = was_waiting;
                            continue;
                        }
                        Arc::new(owned)
                    };
                    if !self.sei_checked && p.key {
                        self.sei_checked = true;
                        self.hdr_from_sei(&p.data);
                    }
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
        let lead = release_lead_ns(vsync);
        let anchor = self.core.platform.vsync_anchor_ns();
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
            if due - now > lead {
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
            let gliding = self.core.clock.gliding();
            let paced = pace_release_ns(&mut self.last_release, pts, due, now, vsync, gliding);
            let at = release_time_ns(paced, anchor, vsync, now);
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

    /// HDR10 mastering data from the first keyframe's prefix SEI (`data` has start codes, as the
    /// filters leave it), for a stream whose container didn't carry it: told to the decoder now,
    /// and kept in the config so a replacement decoder is made with it.
    fn hdr_from_sei(&mut self, data: &[u8]) {
        let Some(h) = nal::hevc_au_sei_hdr(data, 0) else {
            return;
        };
        if let Some(v) = self.s.cfg.video.as_mut() {
            v.hdr = Some(h);
        }
        let took = self.s.decoder.set_hdr_static(&h);
        self.core.log(&format!(
            "video: HDR10 metadata from the stream ({:.0}/{:.4} nits, MaxCLL {}, MaxFALL {}){}",
            h.max_luminance,
            h.min_luminance,
            h.max_cll,
            h.max_fall,
            if took { "" } else { ", decoder reads its own" }
        ));
    }

    /// Reports a decoder that has gone quiet while it should be producing: while playing, and
    /// while working towards the first picture after a seek (where MediaTek decoders have been
    /// seen to freeze). Not while paused with a picture up.
    fn watch(&mut self) {
        let active = (self.core.clock.running() || !self.ready_sent) && !self.waiting_key;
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
            self.core.diag.video_stall(self.core.diag_sample());
            self.core.send(Msg::VideoStall { gen: self.gen });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_smooths_wobble_follows_jumps_and_snaps_to_vsync() {
        let vsync = 16_666_667i64;
        let frame_us = 41_708i64;
        let frame_ns = frame_us * 1000;
        let base_ns = 1_000_000_000i64;
        let mut last = None;

        let mut prev_at = pace_release_ns(
            &mut last,
            Us::ZERO,
            base_ns,
            base_ns - 2 * vsync,
            vsync,
            false,
        );
        assert_eq!(prev_at, base_ns);
        let mut max_err = 0i64;
        for i in 1..=10i64 {
            let wobble = if i % 2 == 0 { -3_000_000 } else { 3_000_000 };
            let due = base_ns + i * frame_ns + wobble;
            let at = pace_release_ns(
                &mut last,
                Us(i * frame_us),
                due,
                due - 2 * vsync,
                vsync,
                false,
            );
            max_err = max_err.max((at - prev_at - frame_ns).abs());
            prev_at = at;
        }
        assert!(max_err < 1_500_000, "got {max_err}");

        // Large jump and gliding follow due directly; never in the past.
        let jumped = prev_at + frame_ns + 25_000_000;
        assert_eq!(
            pace_release_ns(
                &mut last,
                Us(11 * frame_us),
                jumped,
                jumped - vsync,
                vsync,
                false
            ),
            jumped
        );
        assert_eq!(
            pace_release_ns(
                &mut last,
                Us(12 * frame_us),
                jumped,
                jumped + 5,
                vsync,
                true
            ),
            jumped + 5
        );

        let anchor = 5_000_000_000i64;
        let offset = vsync * 8 / 10;
        assert_eq!(
            snap_to_vsync(anchor + 3 * vsync + 4_000_000, anchor, vsync),
            anchor + 3 * vsync - offset
        );
        assert_eq!(release_lead_ns(vsync), 43_333_334);
    }
}
