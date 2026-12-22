//! A simulated device: decoders and an audio output in software, with realistic timing.
//!
//! The decoder takes time per frame, holds a few frames to reorder B-frames, and rejects
//! anything a real one would (input after a flush that doesn't start with a keyframe). The
//! audio output plays in real time and reports its position the way an Android TV does: from
//! its last timestamp, which stops short of the end when the sound runs out. Every frame shown
//! is recorded with its release time, so tests can measure sync and pacing.
//!
//! It is meant to be harder to please than real hardware: writes are taken in part, decoders
//! can fail in every call (and stay failed, as a MediaCodec does), there may be only one
//! decoder of a kind, and outputs can die, die again, or panic the thread that writes to them.

use crate::platform::*;
use shared::codec::audio::encoding;
use shared::codec::DecoderConfig;
use shared::error::{Error, Result};
use shared::time::Us;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SimConfig {
    /// Time to decode one video frame.
    pub decode: Duration,
    pub dolby_vision: bool,
    /// The Dolby Vision profiles (MediaCodec constants) the decoder takes; empty: all.
    pub dolby_vision_profiles: Vec<i32>,
    pub passthrough: Vec<i32>,
    /// How long after `play` the audio hardware first reports a position.
    pub audio_report_delay: Duration,
    /// Frames the decoder holds before output (B-frame reordering).
    pub reorder: usize,
    /// The video decoder freezes (takes input, never outputs) after these flushes, counting
    /// from 1, like a MediaTek decoder after some 4K seeks.
    pub freeze_after_flush: Vec<u32>,
    /// The first `n` video decoders made freeze after giving `k` pictures: `(k, n)`.
    pub freeze_after_frames: Option<(u64, u32)>,
    /// The output turns compressed sound down when opened (a soundbar switched off).
    pub refuse_passthrough: bool,
    /// For 300 ms after a pause, reports repeat the last one from before it, as some TVs do.
    pub stale_report_after_pause: bool,
    /// The video decoder fails (an error from dequeue) as the Nth picture comes out, counting
    /// pictures from every decoder made: a codec error mid-film. A failed decoder fails every
    /// call after, as a MediaCodec in its error state does.
    pub video_errors: Vec<u64>,
    /// The video decoder's Nth flush (counting every decoder's) fails, and the decoder with it.
    pub video_flush_errors: Vec<u32>,
    /// The audio decoder fails as its Nth piece of PCM comes out (counting every decoder's).
    pub audio_errors: Vec<u64>,
    /// The audio decoder's Nth flush (counting every decoder's) fails, and the decoder with it.
    pub audio_flush_errors: Vec<u32>,
    /// The audio output dies at the Nth write, counting writes to every output made, and
    /// refuses every write after (Android's dead AudioTrack: HDMI replugged, audio server
    /// restarted).
    pub audio_deaths: Vec<u64>,
    /// After an output dies, the next this many outputs opened are dead from their first write
    /// (the HDMI link is still coming back).
    pub dead_after_death: u32,
    /// The thread writing the Nth write (counting every output's) panics.
    pub audio_panics: Vec<u64>,
    /// Every Nth picture takes this much longer to decode (a busy TV).
    pub hiccups: Option<(u64, Duration)>,
    /// Reports of what was heard never pass what was written minus this: at the end of the
    /// sound, the last timestamp stops short, as on Android TVs.
    pub report_holdback: Duration,
    /// The most PCM a write takes at once (AudioTrack takes what fits).
    pub max_write: usize,
    /// How many video and audio decoders may exist at once (TVs often allow one).
    pub max_video_decoders: usize,
    pub max_audio_decoders: usize,
    /// Codecs (by MIME type) this device has no decoder for.
    pub unsupported: Vec<&'static str>,
    /// The most PCM channels the output plays as they are (`Platform::max_pcm_channels`).
    pub max_pcm_channels: u16,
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
            freeze_after_frames: None,
            refuse_passthrough: false,
            stale_report_after_pause: false,
            video_errors: Vec::new(),
            video_flush_errors: Vec::new(),
            audio_errors: Vec::new(),
            audio_flush_errors: Vec::new(),
            audio_deaths: Vec::new(),
            dead_after_death: 0,
            audio_panics: Vec::new(),
            hiccups: None,
            report_holdback: Duration::from_millis(60),
            max_write: 4096,
            max_video_decoders: 1,
            max_audio_decoders: 1,
            unsupported: Vec::new(),
            dolby_vision_profiles: Vec::new(),
            max_pcm_channels: 8,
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
    pub audio_flushes: u32,
    pub video_decoders: u32,
    pub audio_decoders: u32,
    pub audio_outputs: u32,
    /// The encoding of every output opened, and how many were refused (compressed sound the
    /// TV turned down).
    pub outputs: Vec<i32>,
    pub refused_outputs: u32,
    /// Pictures out of every video decoder, PCM out of every audio decoder, and writes to
    /// every audio output.
    pub frames_out: u64,
    pub pcm_out: u64,
    pub writes: u64,
    /// Decoder errors and output deaths that happened.
    pub video_failures: u32,
    pub audio_failures: u32,
    pub audio_deaths: u32,
    /// Decoders refused because the device's limit was reached.
    pub refused_decoders: u32,
    /// Outputs still to be opened dead (`dead_after_death`).
    dead_owed: u32,
}

pub struct SimPlatform {
    pub cfg: SimConfig,
    pub world: Arc<Mutex<World>>,
    live_video: Arc<AtomicUsize>,
    live_audio: Arc<AtomicUsize>,
}

impl SimPlatform {
    pub fn new(cfg: SimConfig) -> SimPlatform {
        SimPlatform {
            cfg,
            world: Arc::new(Mutex::new(World::default())),
            live_video: Arc::default(),
            live_audio: Arc::default(),
        }
    }
}

/// Counts a decoder as alive until it is dropped.
struct Live(Arc<AtomicUsize>);

impl Live {
    fn take(n: &Arc<AtomicUsize>, max: usize) -> Option<Live> {
        if n.fetch_add(1, Ordering::AcqRel) >= max {
            n.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Live(n.clone()))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Platform for SimPlatform {
    fn supports(&self, cfg: &DecoderConfig) -> bool {
        let dv_ok = self.cfg.dolby_vision
            && (self.cfg.dolby_vision_profiles.is_empty()
                || cfg
                    .profile
                    .is_some_and(|p| self.cfg.dolby_vision_profiles.contains(&p)));
        (cfg.mime != "video/dolby-vision" || dv_ok) && !self.cfg.unsupported.contains(&cfg.mime)
    }
    fn video_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn VideoDecoder>> {
        let mut w = self.world.lock().unwrap();
        let Some(live) = Live::take(&self.live_video, self.cfg.max_video_decoders) else {
            w.refused_decoders += 1;
            return None;
        };
        w.video_decoders += 1;
        let freeze_at = match self.cfg.freeze_after_frames {
            Some((k, n)) if w.video_decoders <= n => Some(k),
            _ => None,
        };
        Some(Box::new(SimVideo {
            name: format!("sim.{}", cfg.mime),
            cfg: self.cfg.clone(),
            world: self.world.clone(),
            _live: live,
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
            given: 0,
            freeze_at,
        }))
    }
    fn audio_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn AudioDecoder>> {
        let mut w = self.world.lock().unwrap();
        let Some(live) = Live::take(&self.live_audio, self.cfg.max_audio_decoders) else {
            w.refused_decoders += 1;
            return None;
        };
        w.audio_decoders += 1;
        let frame = match cfg.mime {
            "audio/mp4a-latm" => Us(21_333),
            "audio/vnd.dts" | "audio/vnd.dts.hd" => Us(10_667),
            _ => Us(32_000),
        };
        Some(Box::new(SimAudioDecoder {
            frame,
            cfg: self.cfg.clone(),
            world: self.world.clone(),
            _live: live,
            out: VecDeque::new(),
            failed: false,
        }))
    }
    fn max_pcm_channels(&self) -> u16 {
        self.cfg.max_pcm_channels
    }

    fn passthrough(&self, encoding: i32, _rate: u32, _ch: u16) -> bool {
        self.cfg.passthrough.contains(&encoding)
    }
    fn audio_output(&self, format: &AudioFormat) -> Result<Box<dyn AudioOutput>> {
        let pcm = [encoding::PCM_16, encoding::PCM_FLOAT].contains(&format.encoding);
        let mut w = self.world.lock().unwrap();
        if self.cfg.refuse_passthrough && !pcm {
            w.refused_outputs += 1;
            return Err(Error::platform("the output refused compressed sound"));
        }
        w.audio_outputs += 1;
        w.outputs.push(format.encoding);
        let dead = w.dead_owed > 0;
        if dead {
            w.dead_owed -= 1;
        }
        Ok(Box::new(SimAudioOut {
            pcm,
            cfg: self.cfg.clone(),
            world: self.world.clone(),
            dead,
            ..Default::default()
        }))
    }
}

struct SimVideo {
    name: String,
    cfg: SimConfig,
    world: Arc<Mutex<World>>,
    _live: Live,
    inputs: VecDeque<(Us, i64)>,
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
    /// Pictures handed out, and after how many this decoder freezes for good.
    given: u64,
    freeze_at: Option<u64>,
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
        while let Some(&(pts, queued)) = self.inputs.front() {
            // The reorder queue and unreleased output buffers share a finite
            // surface pool. A full pool stalls decoding until a surface returns.
            if self.decoded.len() + self.out.len() >= self.cfg.reorder + SIM_OUTPUT_SLOTS {
                self.busy_until = self.busy_until.max(now);
                break;
            }
            // Decoding continues between polls, starting no earlier than the
            // input arrived or the previous picture finished.
            let start = self.busy_until.max(queued);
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

    fn check(&self) -> Result<()> {
        if self.failed {
            return Err(Error::platform("sim: the video decoder failed"));
        }
        Ok(())
    }
}

impl VideoDecoder for SimVideo {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn queue(&mut self, _data: &[u8], pts: Us, key: bool) -> Result<bool> {
        self.check()?;
        if self.inputs.len() >= SIM_INPUT_SLOTS {
            return Ok(false);
        }
        if self.need_key && !key {
            return Err(Error::platform(
                "sim: first input after flush is not a keyframe",
            ));
        }
        self.need_key = false;
        self.inputs.push_back((pts, mono_ns()));
        Ok(true)
    }
    fn queue_end(&mut self) -> Result<bool> {
        self.check()?;
        self.end_in = true;
        Ok(true)
    }
    fn dequeue(&mut self, wait: Duration) -> Result<Option<VideoOut>> {
        self.check()?;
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
            if !self.frozen
                && self.out.len() < SIM_OUTPUT_SLOTS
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
                self.given += 1;
                if self.freeze_at == Some(self.given) {
                    self.frozen = true;
                }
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
        self.check()?;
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
        self.check()?;
        let mut w = self.world.lock().unwrap();
        w.decoder_flushes += 1;
        if self.cfg.video_flush_errors.contains(&w.decoder_flushes) {
            w.video_failures += 1;
            self.failed = true;
            return Err(Error::platform("sim: flush failed"));
        }
        drop(w);
        self.inputs.clear();
        self.decoded.clear();
        self.out.clear();
        self.need_key = true;
        self.end_in = false;
        self.end_out = false;
        self.flushes += 1;
        self.frozen = self.cfg.freeze_after_flush.contains(&self.flushes)
            || self.freeze_at.is_some_and(|k| self.given >= k);
        Ok(())
    }
}

struct SimAudioDecoder {
    frame: Us,
    cfg: SimConfig,
    world: Arc<Mutex<World>>,
    _live: Live,
    out: VecDeque<Pcm>,
    failed: bool,
}

impl SimAudioDecoder {
    fn check(&self) -> Result<()> {
        if self.failed {
            return Err(Error::platform("sim: the audio decoder failed"));
        }
        Ok(())
    }
}

impl AudioDecoder for SimAudioDecoder {
    fn name(&self) -> String {
        "sim.audio".into()
    }
    fn queue(&mut self, _data: &[u8], pts: Us) -> Result<bool> {
        self.check()?;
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
        self.check()?;
        if self.out.is_empty() {
            return Ok(None);
        }
        let mut w = self.world.lock().unwrap();
        w.pcm_out += 1;
        if self.cfg.audio_errors.contains(&w.pcm_out) {
            w.audio_failures += 1;
            self.failed = true;
            return Err(Error::platform("sim: audio codec error"));
        }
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
        self.check()?;
        let mut w = self.world.lock().unwrap();
        w.audio_flushes += 1;
        if self.cfg.audio_flush_errors.contains(&w.audio_flushes) {
            w.audio_failures += 1;
            self.failed = true;
            return Err(Error::platform("sim: audio flush failed"));
        }
        self.out.clear();
        Ok(())
    }
}

/// Buffer the simulated audio hardware holds.
const SIM_AUDIO_BUFFER: Us = Us::from_ms(400);

#[derive(Default)]
struct SimAudioOut {
    pcm: bool,
    cfg: SimConfig,
    world: Arc<Mutex<World>>,
    written: Us,
    played_before: Us,
    playing_since: Option<i64>,
    /// (written before it, pts) of every write since the flush: what is heard when.
    writes: Vec<(Us, Us)>,
    /// The last report: (heard, when).
    last_report: Option<(Us, i64)>,
    paused: bool,
    /// Until then (ns), reports repeat `last_report`.
    repeat_until: i64,
    dead: bool,
}

impl SimAudioOut {
    fn enqueue(&mut self, now: i64, pts: Us, part: Us) {
        // Once the buffer drains the hardware stops advancing. Time spent
        // waiting for a reconnect cannot consume samples written afterwards.
        if self.playing_since.is_some() && self.played_now(now) == self.written {
            self.played_before = self.written;
            self.playing_since = Some(now);
        }
        self.writes.push((self.written, pts));
        self.written += part;
    }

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
            let n = w.writes;
            if self.cfg.audio_deaths.contains(&n) {
                w.audio_deaths += 1;
                w.dead_owed = self.cfg.dead_after_death;
                self.dead = true;
            }
            drop(w);
            if self.cfg.audio_panics.contains(&n) {
                panic!("sim: the audio output's thread panicked at write {n}");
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
        // PCM is taken in part when it doesn't all fit, in whole frames (4 bytes here).
        let n = if self.pcm {
            data.len().min(self.cfg.max_write.max(4) & !3)
        } else {
            data.len()
        };
        let part = Us(dur.0 * n as i64 / data.len().max(1) as i64);
        self.enqueue(now, pts, part);
        Ok(n)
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
        self.last_report = None;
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
        // What the hardware owns up to: never the last `report_holdback` of what was written.
        // When the sound runs out, the report stops there and stays (no new timestamps come).
        let limit = self.written - Us(self.cfg.report_holdback.as_micros() as i64);
        let reported = played.min(limit).max(Us::ZERO);
        if let Some((last, at)) = self.last_report {
            if reported <= last {
                return Some((last, at));
            }
        }
        self.last_report = Some((reported, now));
        Some((reported, now))
    }
    fn buffered(&self) -> Us {
        // From the last report, as Android does: written minus what was last owned up to.
        let heard = self.last_report.map_or(Us::ZERO, |r| r.0);
        (self.written - heard).max(Us::ZERO)
    }
}

#[test]
fn audio_refill_after_an_underrun_plays_in_real_time() {
    let mut out = SimAudioOut {
        playing_since: Some(0),
        ..Default::default()
    };
    let packet = Us::from_ms(100);
    out.enqueue(0, Us::ZERO, packet);
    out.enqueue(1_000_000_000, packet, packet);
    assert_eq!(out.played_now(1_000_000_000), packet);
    assert_eq!(out.played_now(1_025_000_000), Us::from_ms(125));
    out.enqueue(1_050_000_000, Us::from_ms(200), packet);
    assert_eq!(out.played_now(1_125_000_000), Us::from_ms(225));
}
