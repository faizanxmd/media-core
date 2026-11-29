//! A simulated device: decoders and an audio output in software, with realistic timing.
//!
//! The decoder takes time per frame, holds a few frames to reorder B-frames, and rejects
//! anything a real one would (input after a flush that doesn't start with a keyframe). The
//! audio output plays in real time and reports its position late, like real hardware. Every
//! frame shown is recorded with its release time, so tests can measure sync and pacing.

use crate::codec::audio::encoding;
use crate::codec::DecoderConfig;
use crate::error::{Error, Result};
use crate::platform::*;
use crate::time::Us;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SimConfig {
    /// Time to decode one video frame.
    pub decode: Duration,
    pub dolby_vision: bool,
    pub passthrough: Vec<i32>,
    /// How long after `play` the audio hardware first reports a position.
    pub audio_report_delay: Duration,
    /// Frames the decoder holds before output (B-frame reordering).
    pub reorder: usize,
    /// The video decoder freezes (takes input, never outputs) after these flushes, counting
    /// from 1, like a MediaTek decoder after some 4K seeks.
    pub freeze_after_flush: Vec<u32>,
    /// The output turns compressed sound down when opened (a soundbar switched off).
    pub refuse_passthrough: bool,
    /// For 300 ms after a pause, reports repeat the last one from before it, as some TVs do.
    pub stale_report_after_pause: bool,
    /// The video decoder fails (an error from dequeue) as the Nth picture comes out, counting
    /// pictures from every decoder made: a codec error mid-film.
    pub video_errors: Vec<u64>,
    /// The audio output dies at the Nth write, counting writes to every output made, and
    /// refuses every write after (Android's dead AudioTrack: HDMI replugged, audio server
    /// restarted).
    pub audio_deaths: Vec<u64>,
    /// Every Nth picture takes this much longer to decode (a busy TV).
    pub hiccups: Option<(u64, Duration)>,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            decode: Duration::from_millis(6),
            dolby_vision: true,
            passthrough: vec![encoding::E_AC3, encoding::AC3, encoding::DTS],
            audio_report_delay: Duration::from_millis(0),
            reorder: 3,
            freeze_after_flush: Vec::new(),
            refuse_passthrough: false,
            stale_report_after_pause: false,
            video_errors: Vec::new(),
            audio_deaths: Vec::new(),
            hiccups: None,
        }
    }
}

/// What happened, for the test to inspect.
#[derive(Default)]
pub struct World {
    /// (pts, display time ns) of every shown frame.
    pub shown: Vec<(Us, i64)>,
    pub dropped: u64,
    /// Ground truth of sound: (ns, media time being heard), sampled whenever asked.
    pub heard: Vec<(i64, Us)>,
    pub errors: Vec<String>,
    pub decoder_flushes: u32,
    pub video_decoders: u32,
    pub audio_outputs: u32,
    /// Pictures out of every video decoder, and writes to every audio output.
    pub frames_out: u64,
    pub writes: u64,
    /// Decoder errors and output deaths that happened.
    pub video_failures: u32,
    pub audio_deaths: u32,
}

pub struct SimPlatform {
    pub cfg: SimConfig,
    pub world: Arc<Mutex<World>>,
}

impl SimPlatform {
    pub fn new(cfg: SimConfig) -> SimPlatform {
        SimPlatform {
            cfg,
            world: Arc::new(Mutex::new(World::default())),
        }
    }
}

impl Platform for SimPlatform {
    fn supports(&self, cfg: &DecoderConfig) -> bool {
        cfg.mime != "video/dolby-vision" || self.cfg.dolby_vision
    }
    fn video_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn VideoDecoder>> {
        self.world.lock().unwrap().video_decoders += 1;
        Some(Box::new(SimVideo {
            name: format!("sim.{}", cfg.mime),
            cfg: self.cfg.clone(),
            world: self.world.clone(),
            inputs: VecDeque::new(),
            busy_until: 0,
            decoded: BTreeMap::new(),
            out: BTreeMap::new(),
            next_index: 0,
            need_key: true,
            end_in: false,
            end_out: false,
            sent_format: false,
            flushes: 0,
            frozen: false,
            failed: false,
            decoded_n: 0,
        }))
    }
    fn audio_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn AudioDecoder>> {
        let frame = match cfg.mime {
            "audio/mp4a-latm" => Us(21_333),
            "audio/vnd.dts" | "audio/vnd.dts.hd" => Us(10_667),
            _ => Us(32_000),
        };
        Some(Box::new(SimAudioDecoder {
            frame,
            out: VecDeque::new(),
        }))
    }
    fn passthrough(&self, encoding: i32, _rate: u32, _ch: u16) -> bool {
        self.cfg.passthrough.contains(&encoding)
    }
    fn audio_output(&self, format: &AudioFormat) -> Result<Box<dyn AudioOutput>> {
        let pcm = [encoding::PCM_16, encoding::PCM_FLOAT].contains(&format.encoding);
        if self.cfg.refuse_passthrough && !pcm {
            return Err(Error::platform("the output refused compressed sound"));
        }
        self.world.lock().unwrap().audio_outputs += 1;
        Ok(Box::new(SimAudioOut {
            format: *format,
            cfg: self.cfg.clone(),
            world: self.world.clone(),
            written: Us::ZERO,
            played_before: Us::ZERO,
            playing_since: None,
            writes: Vec::new(),
            last_report: None,
            paused: false,
            repeat_until: 0,
            dead: false,
        }))
    }
}

struct SimVideo {
    name: String,
    cfg: SimConfig,
    world: Arc<Mutex<World>>,
    inputs: VecDeque<Us>,
    busy_until: i64,
    /// Decoded, waiting in the reorder window (pts → ready time).
    decoded: BTreeMap<Us, ()>,
    /// Handed out, waiting for release (index → pts).
    out: BTreeMap<usize, Us>,
    next_index: usize,
    need_key: bool,
    end_in: bool,
    end_out: bool,
    sent_format: bool,
    flushes: u32,
    frozen: bool,
    /// A codec error happened: like a real MediaCodec, it is unusable from then on.
    failed: bool,
    /// Pictures decoded, for the hiccups.
    decoded_n: u64,
}

const SIM_INPUT_SLOTS: usize = 6;
const SIM_OUTPUT_SLOTS: usize = 8;

impl SimVideo {
    /// Advances decoding to `now`.
    fn work(&mut self, now: i64) {
        if self.frozen {
            return;
        }
        let step = self.cfg.decode.as_nanos() as i64;
        while let Some(&pts) = self.inputs.front() {
            let start = self.busy_until.max(now - step);
            if start + step > now {
                break;
            }
            self.decoded_n += 1;
            let extra = match self.cfg.hiccups {
                Some((n, d)) if self.decoded_n.is_multiple_of(n) => d.as_nanos() as i64,
                _ => 0,
            };
            self.busy_until = start + step + extra;
            self.inputs.pop_front();
            self.decoded.insert(pts, ());
        }
    }
}

impl VideoDecoder for SimVideo {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn queue(&mut self, _data: &[u8], pts: Us, key: bool) -> Result<bool> {
        if self.need_key && !key {
            return Err(Error::platform(
                "sim: first input after flush is not a keyframe",
            ));
        }
        self.need_key = false;
        if self.inputs.len() >= SIM_INPUT_SLOTS {
            return Ok(false);
        }
        if self.inputs.is_empty() {
            self.busy_until = self.busy_until.max(mono_ns());
        }
        self.inputs.push_back(pts);
        Ok(true)
    }
    fn queue_end(&mut self) -> Result<bool> {
        self.end_in = true;
        Ok(true)
    }
    fn dequeue(&mut self, wait: Duration) -> Result<Option<VideoOut>> {
        if self.failed {
            return Err(Error::platform("sim: the decoder failed"));
        }
        let deadline = mono_ns() + wait.as_nanos() as i64;
        loop {
            let now = mono_ns();
            self.work(now);
            if !self.sent_format && !self.decoded.is_empty() {
                self.sent_format = true;
                return Ok(Some(VideoOut::Format {
                    width: 1920,
                    height: 1080,
                }));
            }
            let flushing = self.end_in && self.inputs.is_empty();
            if self.out.len() < SIM_OUTPUT_SLOTS
                && (self.decoded.len() > self.cfg.reorder || (flushing && !self.decoded.is_empty()))
            {
                let (&pts, _) = self.decoded.iter().next().unwrap();
                self.decoded.remove(&pts);
                let mut w = self.world.lock().unwrap();
                w.frames_out += 1;
                if self.cfg.video_errors.contains(&w.frames_out) {
                    w.video_failures += 1;
                    self.failed = true;
                    return Err(Error::platform("sim: codec error"));
                }
                drop(w);
                let index = self.next_index;
                self.next_index += 1;
                self.out.insert(index, pts);
                return Ok(Some(VideoOut::Frame { index, pts }));
            }
            if flushing && self.decoded.is_empty() && !self.end_out {
                self.end_out = true;
                return Ok(Some(VideoOut::End));
            }
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(
                Duration::from_micros(500).min(Duration::from_nanos((deadline - now) as u64)),
            );
        }
    }
    fn release(&mut self, index: usize, at_ns: Option<i64>) -> Result<()> {
        let pts = self
            .out
            .remove(&index)
            .ok_or_else(|| Error::platform("sim: release of unknown buffer"))?;
        let mut w = self.world.lock().unwrap();
        match at_ns {
            Some(at) => {
                w.shown.push((pts, at));
            }
            None => w.dropped += 1,
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        self.inputs.clear();
        self.decoded.clear();
        self.out.clear();
        self.need_key = true;
        self.end_in = false;
        self.end_out = false;
        self.flushes += 1;
        self.frozen = self.cfg.freeze_after_flush.contains(&self.flushes);
        self.world.lock().unwrap().decoder_flushes += 1;
        Ok(())
    }
}

struct SimAudioDecoder {
    frame: Us,
    out: VecDeque<Pcm>,
}

impl AudioDecoder for SimAudioDecoder {
    fn name(&self) -> String {
        "sim.audio".into()
    }
    fn queue(&mut self, _data: &[u8], pts: Us) -> Result<bool> {
        if self.out.len() >= 4 {
            return Ok(false);
        }
        let frames = (self.frame.0 * 48_000 / 1_000_000) as usize;
        self.out.push_back(Pcm {
            pts,
            data: vec![0u8; frames * 4],
        });
        Ok(true)
    }
    fn dequeue(&mut self, _wait: Duration) -> Result<Option<Pcm>> {
        Ok(self.out.pop_front())
    }
    fn format(&self) -> Option<AudioFormat> {
        Some(AudioFormat {
            encoding: encoding::PCM_16,
            sample_rate: 48_000,
            channels: 2,
        })
    }
    fn flush(&mut self) -> Result<()> {
        self.out.clear();
        Ok(())
    }
}

/// Buffer the simulated audio hardware holds.
const SIM_AUDIO_BUFFER: Us = Us::from_ms(400);

struct SimAudioOut {
    format: AudioFormat,
    cfg: SimConfig,
    world: Arc<Mutex<World>>,
    written: Us,
    played_before: Us,
    playing_since: Option<i64>,
    /// (written before it, pts) of every write since the flush: what is heard when.
    writes: Vec<(Us, Us)>,
    last_report: Option<(Us, i64)>,
    paused: bool,
    /// Until then (ns), reports repeat `last_report`.
    repeat_until: i64,
    dead: bool,
}

impl SimAudioOut {
    fn played_now(&self, now: i64) -> Us {
        let running = match self.playing_since {
            Some(t) => Us((now - t) / 1000),
            None => Us::ZERO,
        };
        (self.played_before + running).min(self.written)
    }
}

impl AudioOutput for SimAudioOut {
    fn write(&mut self, data: &[u8], pts: Us, dur: Us, wait: Duration) -> Result<usize> {
        if !self.dead {
            let mut w = self.world.lock().unwrap();
            w.writes += 1;
            if self.cfg.audio_deaths.contains(&w.writes) {
                w.audio_deaths += 1;
                self.dead = true;
            }
        }
        if self.dead {
            return Err(Error::platform("sim: the audio output is dead"));
        }
        let now = mono_ns();
        if self.written - self.played_now(now) >= SIM_AUDIO_BUFFER {
            std::thread::sleep(wait);
            return Ok(0);
        }
        let _ = self.format;
        self.writes.push((self.written, pts));
        self.written += dur;
        Ok(data.len())
    }
    fn play(&mut self) {
        if self.playing_since.is_none() {
            let now = mono_ns();
            self.playing_since = Some(now);
            if std::mem::take(&mut self.paused) && self.cfg.stale_report_after_pause {
                self.repeat_until = now + 300_000_000;
            }
        }
    }
    fn pause(&mut self) {
        let now = mono_ns();
        self.played_before = self.played_now(now);
        self.playing_since = None;
        self.paused = true;
    }
    fn flush(&mut self) {
        self.written = Us::ZERO;
        self.played_before = Us::ZERO;
        self.writes.clear();
        if self.playing_since.is_some() {
            self.playing_since = Some(mono_ns());
        }
    }
    fn played(&mut self) -> Option<(Us, i64)> {
        if self.dead {
            return None;
        }
        let since = self.playing_since?;
        if mono_ns() < self.repeat_until {
            if let Some(r) = self.last_report {
                return Some(r);
            }
        }
        let now = mono_ns();
        if now - since < self.cfg.audio_report_delay.as_nanos() as i64
            && self.played_before == Us::ZERO
        {
            return None;
        }
        let played = self.played_now(now);
        // The media time of the sample playing now, from the write it came in.
        let i = self.writes.partition_point(|w| w.0 <= played);
        if i > 0 {
            let (before, pts) = self.writes[i - 1];
            self.world
                .lock()
                .unwrap()
                .heard
                .push((now, pts + (played - before)));
        }
        self.last_report = Some((played, now));
        Some((played, now))
    }
    fn buffered(&self) -> Us {
        self.written - self.played_now(mono_ns())
    }
}
