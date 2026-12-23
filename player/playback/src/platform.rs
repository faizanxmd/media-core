//! What the player needs from the device: decoders and an audio output.
//!
//! These traits are shaped like Android's MediaCodec and AudioTrack because that is where
//! they run, but nothing here depends on Android. `sim` implements them in software with
//! realistic timing, which is how the whole player is tested on a desktop.

use crate::decoding::DecoderConfig;
use shared::error::Result;
use shared::time::Us;
use std::time::Duration;

/// The device: asked for decoders and outputs as tracks are chosen.
pub trait Platform: Send + Sync {
    /// Cheap check: does the device have a decoder for `cfg`? (No decoder is created.)
    fn supports(&self, cfg: &DecoderConfig) -> bool;
    /// A decoder for `cfg` drawing to the screen, or `None` when the device has none.
    fn video_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn VideoDecoder>>;
    /// A decoder from `cfg` to PCM, or `None`.
    fn audio_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn AudioDecoder>>;
    /// Can compressed audio of this AudioFormat encoding go straight to the output?
    fn passthrough(&self, encoding: i32, sample_rate: u32, channels: u16) -> bool;
    fn audio_output(&self, format: &AudioFormat) -> Result<Box<dyn AudioOutput>>;
    /// The most channels of PCM the output plays as they are (2: stereo speakers,
    /// headphones; 6 or 8: a receiver over HDMI). Sound a server decodes is mixed down to
    /// this on its side, so no more is sent than is heard.
    fn max_pcm_channels(&self) -> u16 {
        8
    }
    /// Monotonic time in nanoseconds, the clock decoders schedule frames against
    /// (System.nanoTime on Android).
    fn now_ns(&self) -> i64 {
        mono_ns()
    }
    /// The screen's refresh period, for aligning frames (16.68 ms at 60 Hz).
    fn vsync(&self) -> Duration {
        Duration::from_nanos(16_683_333)
    }
    /// A recent vsync's monotonic time (`now_ns`'s clock), when the device samples it: with
    /// `vsync` it gives the grid frames are snapped to. `None`: no grid, frames go at their due time.
    fn vsync_anchor_ns(&self) -> Option<i64> {
        None
    }
    /// Raise the current thread's scheduling priority for real-time audio/video work.
    fn boost_thread(&self) {}
    /// A line for the device log: what the player is waiting on, for diagnosis.
    fn log(&self, _line: &str) {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoOut {
    /// A decoded picture, waiting to be shown or dropped.
    Frame { index: usize, pts: Us },
    /// The picture size or format changed (applies to the frames that follow).
    Format { width: u32, height: u32 },
    /// The decoder has finished everything it was given.
    End,
}

pub trait VideoDecoder: Send {
    /// Decoder name, for stats ("c2.mtk.hevc.decoder").
    fn name(&self) -> String;
    /// Hands one access unit to the decoder. `Ok(false)`: no input slot free right now.
    fn queue(&mut self, data: &[u8], pts: Us, key: bool) -> Result<bool>;
    fn queue_end(&mut self) -> Result<bool>;
    /// Waits up to `wait` for output.
    fn dequeue(&mut self, wait: Duration) -> Result<Option<VideoOut>>;
    /// Shows frame `index` at monotonic time `at_ns`, or drops it with `None`.
    fn release(&mut self, index: usize, at_ns: Option<i64>) -> Result<()>;
    /// Forgets everything queued; the next input must be a keyframe.
    fn flush(&mut self) -> Result<()>;
    /// HDR10 mastering data found in the stream itself (prefix SEI) after the decoder was made
    /// without it. True if the decoder took it.
    fn set_hdr_static(&mut self, _hdr: &shared::media::HdrStatic) -> bool {
        false
    }
}

/// Decoded audio, interleaved.
#[derive(Clone, Debug)]
pub struct Pcm {
    pub pts: Us,
    pub data: Vec<u8>,
}

pub trait AudioDecoder: Send {
    fn name(&self) -> String;
    fn queue(&mut self, data: &[u8], pts: Us) -> Result<bool>;
    fn dequeue(&mut self, wait: Duration) -> Result<Option<Pcm>>;
    /// The PCM format coming out, known after the first output.
    fn format(&self) -> Option<AudioFormat>;
    fn flush(&mut self) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    /// AudioFormat.ENCODING_*: PCM_16, PCM_FLOAT, or a compressed one for passthrough.
    pub encoding: i32,
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioFormat {
    pub fn is_pcm(&self) -> bool {
        matches!(self.encoding, 2 | 3 | 4 | 21 | 22)
    }
    /// Bytes per frame for PCM.
    pub fn frame_bytes(&self) -> usize {
        let sample = match self.encoding {
            3 => 1,
            4 | 22 => 4,
            21 => 3,
            _ => 2,
        };
        sample * self.channels as usize
    }
}

pub trait AudioOutput: Send {
    /// Writes as much of `data` as fits, waiting at most `wait`; returns the bytes taken.
    /// `pts` is the time of the first byte and `dur` how long all of `data` plays.
    fn write(&mut self, data: &[u8], pts: Us, dur: Us, wait: Duration) -> Result<usize>;
    fn play(&mut self);
    fn pause(&mut self);
    /// Drops everything written and not yet heard.
    fn flush(&mut self);
    /// How much has been heard since the last flush, and when (monotonic ns), from the
    /// hardware's own timestamp. `None` until the hardware reports.
    fn played(&mut self) -> Option<(Us, i64)>;
    /// Written but not yet heard.
    fn buffered(&self) -> Us;
    /// Total media duration written to the output since the last flush.
    fn written(&self) -> Us {
        self.buffered()
    }
    fn set_volume(&mut self, _v: f32) {}
}

#[repr(C)]
struct Timespec {
    sec: std::os::raw::c_long,
    nsec: std::os::raw::c_long,
}

extern "C" {
    fn clock_gettime(clock: std::os::raw::c_int, ts: *mut Timespec) -> std::os::raw::c_int;
}

/// The monotonic clock's id. Linux and Android: CLOCK_MONOTONIC (1), the clock of
/// System.nanoTime and MediaCodec. Apple: CLOCK_UPTIME_RAW (8), which is mach_absolute_time in
/// nanoseconds, the host clock CoreMedia and CoreAudio time frames and sound against.
#[cfg(not(target_vendor = "apple"))]
const MONOTONIC: std::os::raw::c_int = 1;
#[cfg(target_vendor = "apple")]
const MONOTONIC: std::os::raw::c_int = 8;

/// The monotonic clock in nanoseconds (`MONOTONIC`).
#[allow(clippy::unnecessary_cast)] // c_long is 32-bit on armv7
pub fn mono_ns() -> i64 {
    let mut ts = Timespec { sec: 0, nsec: 0 };
    // SAFETY: clock_gettime writes one timespec into a valid pointer.
    unsafe { clock_gettime(MONOTONIC, &mut ts) };
    ts.sec as i64 * 1_000_000_000 + ts.nsec as i64
}
