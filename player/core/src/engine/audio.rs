//! The audio lane: compressed frames straight to the TV, or decoded PCM, into the audio output.
//! It also drives the clock: what the hardware reports as heard *is* the current time.

use super::core::{lock, AudioPath, Core, Msg};
use super::queue::Pop;
use crate::error::{Error, Result};
use crate::media::{Kind, Packet};
use crate::platform::{AudioFormat, AudioOutput};
use crate::time::Us;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// Report ready once this much is written (or the input ended).
const READY_AT: Us = Us::from_ms(120);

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
    /// Media time of the first byte written since the last flush.
    anchor: Option<Us>,
    chunk: Option<Chunk>,
    pending: Option<Packet>,
    running: bool,
    volume: f32,
    ready_sent: bool,
    input_ended: bool,
    end_sent: bool,
    written_since_flush: bool,
}

pub(super) fn run(core: Arc<Core>, path: AudioPath) {
    let mut lane = Lane {
        core,
        path,
        out: None,
        out_format: None,
        gen: 0,
        keep_from: None,
        anchor: None,
        chunk: None,
        pending: None,
        running: false,
        volume: -1.0,
        ready_sent: false,
        input_ended: false,
        end_sent: false,
        written_since_flush: false,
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
        self.chunk = None;
        self.pending = None;
        self.running = false;
        self.ready_sent = false;
        self.input_ended = false;
        self.end_sent = false;
        self.written_since_flush = false;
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

    fn decode(&mut self) -> Result<bool> {
        let mut moved = false;
        let keep = self.keep_from();
        let AudioPath::Decode { decoder, .. } = &mut self.path else {
            unreachable!()
        };
        // Feed.
        for _ in 0..4 {
            let p = match self.pending.take() {
                Some(p) => p,
                None => match self.core.audio.pop(self.gen, Duration::ZERO) {
                    Pop::Packet(p) => p,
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
        let format = match &self.path {
            AudioPath::Passthrough { format, .. } => *format,
            AudioPath::Decode { decoder, .. } => decoder
                .format()
                .ok_or_else(|| Error::platform("no PCM format"))?,
        };
        if self.out_format != Some(format) {
            self.out = None;
        }
        if self.out.is_none() {
            let mut o = self.core.platform.audio_output(&format)?;
            o.set_volume(*lock(&self.core.volume));
            self.out = Some(o);
            self.out_format = Some(format);
            self.running = false;
        }
        let out = self.out.as_mut().unwrap();
        let len = chunk.data.len();
        let left = len - chunk.at;
        // Time of the first unwritten byte, and how long the rest plays.
        let pts = chunk.pts + Us(chunk.dur.0 * chunk.at as i64 / len as i64);
        let dur = Us(chunk.dur.0 * left as i64 / len as i64);
        let n = out.write(&chunk.data[chunk.at..], pts, dur, Duration::from_millis(8))?;
        if n > 0 && self.anchor.is_none() {
            self.anchor = Some(pts);
        }
        if n > 0 {
            self.written_since_flush = true;
        }
        chunk.at += n;
        if chunk.at >= chunk.data.len() {
            self.chunk = None;
        }
        Ok(n > 0)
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
        let drained = self.chunk.is_none() && self.pending.is_none() && buffered <= Us::ZERO;
        if self.input_ended
            && drained
            && !self.end_sent
            && (self.running || !self.written_since_flush)
        {
            self.end_sent = true;
            self.core.send(Msg::LaneEnded {
                kind: Kind::Audio,
                gen: self.gen,
            });
        }
    }
}
