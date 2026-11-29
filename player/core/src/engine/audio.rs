//! The audio lane: compressed frames straight to the TV, or decoded PCM, into the audio output.
//! It also drives the clock: what the hardware reports as heard *is* the current time.

use super::core::{lock, AudioPath, Core, Msg};
use super::queue::Pop;
use crate::codec::audio::encoding;
use crate::error::{Error, Result};
use crate::media::{Kind, Packet};
use crate::platform::{AudioFormat, AudioOutput};
use crate::time::Us;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

/// Report ready once this much is written (or the input ended).
const READY_AT: Us = Us::from_ms(120);
/// A jump in the audio's timestamps bigger than this is a gap (or overlap) in the file.
const GAP: Us = Us::from_ms(200);
/// Once everything is written, the sound has ended this long after what was buffered has had
/// time to play: TVs stop reporting short of the end (Android's last timestamp lags the last
/// sample), so the reports alone would never say so.
const DRAIN_SLACK: Duration = Duration::from_millis(250);

struct Chunk {
    data: Vec<u8>,
    pts: Us,
    /// How long all of `data` plays.
    dur: Us,
    at: usize,
}

struct Lane {
    core: Arc<Core>,
    path: AudioPath,
    out: Option<Box<dyn AudioOutput>>,
    out_format: Option<AudioFormat>,
    gen: u64,
    keep_from: Option<Us>,
    /// Media time of the first byte written since the last flush: the clock is the anchor
    /// plus what the hardware has played.
    anchor: Option<Us>,
    /// Where the next chunk's timestamp should be, if the audio is continuous.
    next_pts: Option<Us>,
    /// Gaps still on their way to the speakers: (played position they are heard at, size).
    gaps: VecDeque<(Us, Us)>,
    chunk: Option<Chunk>,
    pending: Option<Packet>,
    running: bool,
    volume: f32,
    ready_sent: bool,
    input_ended: bool,
    end_sent: bool,
    /// Everything is written: by then the speakers have played it all.
    drained_by: Option<Instant>,
    written_since_flush: bool,
    /// What the hardware last said it had played since the flush.
    played: Us,
    /// The output took sound: if it fails now, it died (rather than refused to start).
    out_worked: bool,
    /// When outputs that died were replaced, in the last half minute.
    revived: VecDeque<Instant>,
}

/// Outputs that die are replaced at most this many times in `REVIVE_WINDOW`; then the sound
/// is given up on, as broken.
const MAX_REVIVALS: usize = 3;
const REVIVE_WINDOW: Duration = Duration::from_secs(30);

pub(super) fn run(core: Arc<Core>, path: AudioPath) {
    let mut lane = Lane {
        core,
        path,
        out: None,
        out_format: None,
        gen: 0,
        keep_from: None,
        anchor: None,
        next_pts: None,
        gaps: VecDeque::new(),
        chunk: None,
        pending: None,
        running: false,
        volume: -1.0,
        ready_sent: false,
        input_ended: false,
        end_sent: false,
        drained_by: None,
        written_since_flush: false,
        played: Us::ZERO,
        out_worked: false,
        revived: VecDeque::new(),
    };
    while !lane.core.stopping() {
        if let Err(e) = lane.step() {
            lane.core.send(Msg::LaneError {
                kind: Kind::Audio,
                error: e,
            });
            let g = lane.gen;
            while lane.core.gen() == g && !lane.core.stopping() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    if let Some(o) = lane.out.as_mut() {
        o.pause();
        o.flush();
    }
}

impl Lane {
    fn reset(&mut self, gen: u64) -> Result<()> {
        if let Some(next) = lock(&self.core.audio_next).take() {
            self.path = next;
        }
        if let Some(o) = self.out.as_mut() {
            o.pause();
            o.flush();
        }
        if let AudioPath::Decode { decoder, .. } = &mut self.path {
            decoder.flush()?;
        }
        // A different format needs a different output.
        if let (Some(f), AudioPath::Passthrough { format, .. }) = (self.out_format, &self.path) {
            if f != *format {
                self.out = None;
                self.out_format = None;
            }
        }
        self.gen = gen;
        self.keep_from = None;
        self.anchor = None;
        self.next_pts = None;
        self.gaps.clear();
        self.chunk = None;
        self.pending = None;
        self.running = false;
        self.ready_sent = false;
        self.input_ended = false;
        self.end_sent = false;
        self.drained_by = None;
        self.written_since_flush = false;
        self.played = Us::ZERO;
        let label = match &self.path {
            AudioPath::Passthrough { label, .. } | AudioPath::Decode { label, .. } => label.clone(),
        };
        self.core.stats().audio_path = label;
        Ok(())
    }

    fn step(&mut self) -> Result<()> {
        let g = self.core.gen();
        if g != self.gen {
            self.reset(g)?;
        }
        self.follow_control();
        let mut busy = false;
        if self.chunk.is_none() {
            busy |= self.next_chunk()?;
            if let Some(c) = &self.chunk {
                let (pts, dur) = (c.pts, c.dur);
                self.note_gap(pts, dur);
            }
        }
        busy |= self.write()?;
        self.sync_clock();
        self.report();
        if !busy {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Plays or pauses the output as control asks; applies the volume.
    fn follow_control(&mut self) {
        let want = self.core.audio_run.load(Ordering::Acquire);
        let vol = *lock(&self.core.volume);
        if let Some(o) = self.out.as_mut() {
            if want != self.running {
                if want {
                    o.play()
                } else {
                    o.pause()
                }
                self.running = want;
            }
            if vol != self.volume {
                o.set_volume(vol);
                self.volume = vol;
            }
        }
    }

    fn may_revive(&mut self) -> bool {
        let now = Instant::now();
        while self
            .revived
            .front()
            .is_some_and(|t| now.duration_since(*t) > REVIVE_WINDOW)
        {
            self.revived.pop_front();
        }
        if self.revived.len() >= MAX_REVIVALS {
            return false;
        }
        self.revived.push_back(now);
        true
    }

    fn keep_from(&mut self) -> Option<Us> {
        if self.keep_from.is_none() {
            self.keep_from = self.core.keep_from(self.gen);
        }
        self.keep_from
    }

    /// Gets the next piece of output ready. True if anything moved.
    fn next_chunk(&mut self) -> Result<bool> {
        match &mut self.path {
            AudioPath::Passthrough { .. } => {
                let p = match self.core.audio.pop(self.gen, Duration::from_millis(4)) {
                    Pop::Packet(p) => p,
                    Pop::Ended => {
                        self.input_ended = true;
                        return Ok(false);
                    }
                    _ => return Ok(false),
                };
                if p.data.is_empty() {
                    return Ok(true); // nothing to play (a damaged or padding block)
                }
                self.atmos(&p.data);
                let dur = p
                    .duration
                    .or_else(|| crate::codec::audio::frame_duration(&p.data))
                    .unwrap_or(Us::from_ms(32));
                if self.keep_from().is_some_and(|k| p.pts + dur <= k) {
                    return Ok(true); // before the target
                }
                self.chunk = Some(Chunk {
                    data: p.data,
                    pts: p.pts,
                    dur,
                    at: 0,
                });
                Ok(true)
            }
            AudioPath::Decode { .. } => self.decode(),
        }
    }

    /// DD+ with Atmos goes to the TV as Atmos (E-AC-3 JOC) when it takes that: decided from the
    /// first frame, before the output opens. The bitstream is the same either way.
    fn atmos(&mut self, frame: &[u8]) {
        if self.out.is_some() {
            return;
        }
        let AudioPath::Passthrough { format, label } = &mut self.path else {
            return;
        };
        if format.encoding == encoding::E_AC3
            && crate::codec::audio::eac3_atmos(frame)
            && self.core.platform.passthrough(
                encoding::E_AC3_JOC,
                format.sample_rate,
                format.channels,
            )
        {
            format.encoding = encoding::E_AC3_JOC;
            *label = "DD+ Atmos (to the TV)".into();
            self.core.stats().audio_path = label.clone();
        }
    }

    fn decode(&mut self) -> Result<bool> {
        let mut moved = false;
        let keep = self.keep_from();
        let AudioPath::Decode {
            decoder, filters, ..
        } = &mut self.path
        else {
            unreachable!()
        };
        // Feed.
        for _ in 0..4 {
            let p = match self.pending.take() {
                Some(p) => p,
                None => match self.core.audio.pop(self.gen, Duration::ZERO) {
                    Pop::Packet(mut p) => {
                        for f in filters.iter_mut() {
                            f.apply(&mut p)?;
                        }
                        p
                    }
                    Pop::Ended => {
                        self.input_ended = true;
                        break;
                    }
                    _ => break,
                },
            };
            if decoder.queue(&p.data, p.pts)? {
                moved = true;
            } else {
                self.pending = Some(p);
                break;
            }
        }
        // Take PCM out, trimmed to the target.
        if let Some(pcm) = decoder.dequeue(Duration::from_millis(if moved { 0 } else { 3 }))? {
            moved = true;
            let fmt = decoder
                .format()
                .ok_or_else(|| Error::platform("audio decoder gave no format"))?;
            let mut data = pcm.data;
            let mut pts = pcm.pts;
            if let Some(k) = keep {
                if pts < k {
                    let fb = fmt.frame_bytes();
                    let frames =
                        ((k - pts).0 as i128 * fmt.sample_rate as i128 / 1_000_000) as usize;
                    let cut = (frames * fb).min(data.len());
                    data.drain(..cut);
                    pts = k;
                }
            }
            if !data.is_empty() {
                let frames = data.len() / fmt.frame_bytes().max(1);
                let dur = Us((frames as i64) * 1_000_000 / fmt.sample_rate.max(1) as i64);
                self.chunk = Some(Chunk {
                    data,
                    pts,
                    dur,
                    at: 0,
                });
            }
        }
        Ok(moved)
    }

    /// Writes the current chunk into the output. True if anything was written.
    fn write(&mut self) -> Result<bool> {
        let Some(chunk) = self.chunk.as_mut() else {
            return Ok(false);
        };
        // The picture is playing on its own (the sound starts later than it): the first sound
        // waits until it is due, or the clock would jump to it.
        let clock = &self.core.clock;
        if self.anchor.is_none() && clock.running() && !clock.from_audio() {
            let now = clock.now(self.core.now_ns());
            if chunk.pts > now + Us::from_ms(40) {
                return Ok(false);
            }
        }
        let format = match &self.path {
            AudioPath::Passthrough { format, .. } => *format,
            AudioPath::Decode { decoder, .. } => decoder
                .format()
                .ok_or_else(|| Error::platform("no PCM format"))?,
        };
        if self.out_format != Some(format) {
            // A new output (the stream changed format) counts from zero: so does the clock's
            // anchor, from the first byte written to it.
            self.out = None;
            self.anchor = None;
            self.played = Us::ZERO;
            self.gaps.clear();
        }
        if self.out.is_none() {
            let mut o = self.core.platform.audio_output(&format)?;
            o.set_volume(*lock(&self.core.volume));
            self.out = Some(o);
            self.out_format = Some(format);
            self.running = false;
            self.out_worked = false;
        }
        let out = self.out.as_mut().unwrap();
        let len = chunk.data.len();
        let left = len - chunk.at;
        // Time of the first unwritten byte, and how long the rest plays.
        let pts = chunk.pts + Us(chunk.dur.0 * chunk.at as i64 / len as i64);
        let dur = Us(chunk.dur.0 * left as i64 / len as i64);
        let n = match out.write(&chunk.data[chunk.at..], pts, dur, Duration::from_millis(8)) {
            Ok(n) => n,
            Err(e) if self.out_worked && self.may_revive() => {
                // The output died under us (Android's dead AudioTrack: HDMI replugged, the
                // audio server restarted). A new one carries on from here; what the old one
                // held is lost, and the clock re-anchors on the new one.
                self.core
                    .log(&format!("sound output died ({e}): opening a new one"));
                self.out = None;
                self.out_format = None;
                self.anchor = None;
                self.played = Us::ZERO;
                self.gaps.clear();
                self.running = false;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        if n > 0 {
            if self.anchor.is_none() {
                self.anchor = Some(pts);
            }
            self.drained_by = None;
            self.written_since_flush = true;
            self.out_worked = true;
        }
        chunk.at += n;
        if chunk.at >= chunk.data.len() {
            self.chunk = None;
        }
        Ok(n > 0)
    }

    /// The hardware plays what it is given back to back, so a hole in the file's audio would
    /// leave the clock (anchor + played) behind the picture by the hole's size for good. A gap is
    /// noted with the point it will be heard at (everything written so far), and the anchor
    /// moves when the speakers get there.
    fn note_gap(&mut self, pts: Us, dur: Us) {
        if let (Some(want), Some(out)) = (self.next_pts, self.out.as_ref()) {
            let gap = pts - want;
            if self.anchor.is_some() && gap.0.abs() > GAP.0 {
                let heard_at = self.played + out.buffered();
                self.gaps.push_back((heard_at, gap));
            }
        }
        self.next_pts = Some(pts + dur);
    }

    /// Moves the clock to what the speakers are actually playing.
    fn sync_clock(&mut self) {
        if !self.running {
            return;
        }
        let (Some(anchor), Some(out)) = (self.anchor, self.out.as_mut()) else {
            return;
        };
        if let Some((played, at)) = out.played() {
            // A report that no more sound was heard (the sound ran out, or the TV repeats its
            // last timestamp) says nothing about the time: following it would hold the
            // picture still.
            if played <= self.played && self.played > Us::ZERO {
                return;
            }
            self.played = played;
            let mut anchor = anchor;
            while let Some(&(heard_at, gap)) = self.gaps.front() {
                if played < heard_at {
                    break;
                }
                anchor += gap;
                self.gaps.pop_front();
            }
            self.anchor = Some(anchor);
            if played > Us::ZERO {
                if let Some(fix) = self.core.clock.sync_audio(anchor + played, at) {
                    self.core.stats().audio_drift_ms = fix.0 as f32 / 1000.0;
                }
            }
        }
    }

    fn report(&mut self) {
        let buffered = self.out.as_ref().map_or(Us::ZERO, |o| o.buffered());
        if !self.ready_sent && (buffered >= READY_AT || (self.input_ended && self.chunk.is_none()))
        {
            self.ready_sent = true;
            self.core.send(Msg::AudioReady { gen: self.gen });
        }
        if !self.input_ended || self.chunk.is_some() || self.pending.is_some() || self.end_sent {
            return;
        }
        let done = if !self.written_since_flush {
            true
        } else if self.running {
            let by = *self.drained_by.get_or_insert_with(|| {
                Instant::now() + Duration::from_micros(buffered.0.max(0) as u64) + DRAIN_SLACK
            });
            buffered <= Us::ZERO || Instant::now() >= by
        } else {
            // Paused: what is left plays after the pause.
            self.drained_by = None;
            false
        };
        if done {
            self.end_sent = true;
            self.core.send(Msg::LaneEnded {
                kind: Kind::Audio,
                gen: self.gen,
            });
        }
    }
}
