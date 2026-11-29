//! The engine's decoder traits on top of MediaCodec.

use crate::mediacodec::{Codec, Output};
use crate::ndk::{ANativeWindow, BUFFER_FLAG_CODEC_CONFIG, BUFFER_FLAG_END_OF_STREAM};
use coreplayer::codec::DecoderConfig;
use coreplayer::platform::{AudioDecoder, AudioFormat, Pcm, VideoDecoder, VideoOut};
use coreplayer::{Result, Us};
use std::time::Duration;

/// MediaCodec forgets the setup bytes (csd) given at configure time when it is flushed, and
/// then takes input forever without producing anything. So a flush with nothing queued since
/// the last one is skipped, and after a real flush the setup bytes are queued again, marked as
/// codec config, before the next sample.
/// Added to every timestamp on the way in and taken off on the way out, as ExoPlayer does, so
/// the decoder never sees zero or negative times (some treat those as "no time", and B-frames
/// and edit lists make times before zero).
const PTS_BASE: i64 = 1_000_000_000_000;

struct Setup {
    csd: Vec<Vec<u8>>,
    /// How many of `csd` still have to be queued again.
    owed: usize,
    /// Something was queued since start or the last flush.
    fed: bool,
}

impl Setup {
    fn new(cfg: &DecoderConfig) -> Setup {
        Setup {
            csd: cfg.csd.clone(),
            owed: 0,
            fed: false,
        }
    }

    /// Queues what's owed; false while the codec has no free input buffer for it.
    fn repay(&mut self, codec: &mut Codec) -> Result<bool> {
        while self.owed > 0 {
            let i = self.csd.len() - self.owed;
            if !codec.queue(&self.csd[i], 0, BUFFER_FLAG_CODEC_CONFIG)? {
                return Ok(false);
            }
            self.owed -= 1;
        }
        Ok(true)
    }

    fn flush(&mut self, codec: &mut Codec) -> Result<()> {
        if !self.fed {
            return Ok(());
        }
        codec.flush()?;
        self.fed = false;
        self.owed = self.csd.len();
        Ok(())
    }
}

pub struct Video {
    codec: Codec,
    setup: Setup,
    /// A frame came out since start or the last flush (logged once each time, for debugging).
    out: bool,
    /// Until this time after start, samples wait. MediaTek's TV decoders set up their display
    /// path for a moment after start() returns and silently drop what arrives meanwhile (seen
    /// on a TCL TV: ExoPlayer's first sample comes ~100 ms after start and plays; ours came at
    /// once and the decoder never initialised).
    warm_until: Option<std::time::Instant>,
}

/// How long a fresh video decoder is left alone before the first sample.
const WARM_UP: Duration = Duration::from_millis(150);

impl Video {
    pub fn open(name: &str, cfg: &DecoderConfig, window: *mut ANativeWindow) -> Result<Video> {
        Ok(Video {
            codec: Codec::open(name, cfg, window)?,
            setup: Setup::new(cfg),
            out: false,
            warm_until: Some(std::time::Instant::now() + WARM_UP),
        })
    }
}

impl VideoDecoder for Video {
    fn name(&self) -> String {
        self.codec.name.clone()
    }
    fn queue(&mut self, data: &[u8], pts: Us, key: bool) -> Result<bool> {
        if let Some(t) = self.warm_until {
            if std::time::Instant::now() < t {
                return Ok(false);
            }
            self.warm_until = None;
        }
        if !self.setup.repay(&mut self.codec)? {
            return Ok(false);
        }
        // No key-frame flag: ExoPlayer never sets one on input, and vendor decoders are only
        // tested with what ExoPlayer does.
        let ok = self.codec.queue(data, pts.0 + PTS_BASE, 0)?;
        if ok && !self.setup.fed {
            let msg = format!(
                "video: first sample {} bytes, key {key}, at {pts}",
                data.len()
            );
            crate::ndk::log(crate::ndk::LOG_INFO, &msg);
        }
        self.setup.fed |= ok;
        Ok(ok)
    }
    fn queue_end(&mut self) -> Result<bool> {
        let ok = self.codec.queue(&[], 0, BUFFER_FLAG_END_OF_STREAM)?;
        self.setup.fed |= ok;
        Ok(ok)
    }
    fn dequeue(&mut self, wait: Duration) -> Result<Option<VideoOut>> {
        match self.codec.dequeue(wait.as_micros() as i64)? {
            Output::Buffer { index, info } => {
                if info.flags & BUFFER_FLAG_END_OF_STREAM != 0 {
                    self.codec.release(index, None)?;
                    return Ok(Some(VideoOut::End));
                }
                if !self.out {
                    self.out = true;
                    let pts = Us(info.presentation_time_us - PTS_BASE);
                    crate::ndk::log(crate::ndk::LOG_INFO, &format!("video: first frame {pts}"));
                }
                Ok(Some(VideoOut::Frame {
                    index,
                    pts: Us(info.presentation_time_us - PTS_BASE),
                }))
            }
            Output::FormatChanged => {
                let f = self.codec.output_format();
                let w = f.get_int("width").unwrap_or(0);
                let h = f.get_int("height").unwrap_or(0);
                // The visible part, when the decoder reports a crop.
                let (cl, cr, ct, cb) = (
                    f.get_int("crop-left"),
                    f.get_int("crop-right"),
                    f.get_int("crop-top"),
                    f.get_int("crop-bottom"),
                );
                let (w, h) = match (cl, cr, ct, cb) {
                    (Some(l), Some(r), Some(t), Some(b)) => (r - l + 1, b - t + 1),
                    _ => (w, h),
                };
                crate::ndk::log(crate::ndk::LOG_INFO, &format!("video: output {w}x{h}"));
                Ok(Some(VideoOut::Format {
                    width: w.max(0) as u32,
                    height: h.max(0) as u32,
                }))
            }
            Output::None => Ok(None),
        }
    }
    fn release(&mut self, index: usize, at_ns: Option<i64>) -> Result<()> {
        self.codec.release(index, at_ns)
    }
    fn flush(&mut self) -> Result<()> {
        self.out = false;
        self.setup.flush(&mut self.codec)
    }
}

pub struct Audio {
    codec: Codec,
    setup: Setup,
    format: Option<AudioFormat>,
}

impl Audio {
    pub fn open(name: &str, cfg: &DecoderConfig) -> Result<Audio> {
        Ok(Audio {
            codec: Codec::open(name, cfg, std::ptr::null_mut())?,
            setup: Setup::new(cfg),
            format: None,
        })
    }
}

impl AudioDecoder for Audio {
    fn name(&self) -> String {
        self.codec.name.clone()
    }
    fn queue(&mut self, data: &[u8], pts: Us) -> Result<bool> {
        if !self.setup.repay(&mut self.codec)? {
            return Ok(false);
        }
        let ok = self.codec.queue(data, pts.0 + PTS_BASE, 0)?;
        self.setup.fed |= ok;
        Ok(ok)
    }
    fn dequeue(&mut self, wait: Duration) -> Result<Option<Pcm>> {
        loop {
            match self.codec.dequeue(wait.as_micros() as i64)? {
                Output::Buffer { index, info } => {
                    let data = self.codec.output_bytes(index, &info);
                    self.codec.release(index, None)?;
                    if data.is_empty() {
                        return Ok(None);
                    }
                    if self.format.is_none() {
                        self.read_format();
                    }
                    return Ok(Some(Pcm {
                        pts: Us(info.presentation_time_us - PTS_BASE),
                        data,
                    }));
                }
                Output::FormatChanged => {
                    self.read_format();
                    continue;
                }
                Output::None => return Ok(None),
            }
        }
    }
    fn format(&self) -> Option<AudioFormat> {
        self.format
    }
    fn flush(&mut self) -> Result<()> {
        self.setup.flush(&mut self.codec)
    }
}

impl Audio {
    fn read_format(&mut self) {
        let f = self.codec.output_format();
        self.format = Some(AudioFormat {
            // pcm-encoding is absent for 16-bit on older decoders.
            encoding: f.get_int("pcm-encoding").unwrap_or(2),
            sample_rate: f.get_int("sample-rate").unwrap_or(48_000) as u32,
            channels: f.get_int("channel-count").unwrap_or(2) as u16,
        });
    }
}
