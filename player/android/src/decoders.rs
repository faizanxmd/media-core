//! The engine's decoder traits on top of MediaCodec.

use crate::codec::{
    log, BufferInfo, Output, RawCodec, BUFFER_FLAG_CODEC_CONFIG, BUFFER_FLAG_END_OF_STREAM,
};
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
    fn repay(&mut self, codec: &mut impl RawCodec) -> Result<bool> {
        while self.owed > 0 {
            let i = self.csd.len() - self.owed;
            if !codec.queue(&self.csd[i], 0, BUFFER_FLAG_CODEC_CONFIG)? {
                return Ok(false);
            }
            self.owed -= 1;
        }
        Ok(true)
    }

    fn flush(&mut self, codec: &mut impl RawCodec) -> Result<()> {
        if !self.fed {
            return Ok(());
        }
        codec.flush()?;
        self.fed = false;
        self.owed = self.csd.len();
        Ok(())
    }
}

/// Optional codec extensions beyond `RawCodec` (such as runtime `setParameters`).
pub(crate) trait CodecExt {
    fn set_hdr_static(&mut self, _hdr_info: &[u8]) -> bool {
        false
    }
}

pub struct Video<C> {
    codec: C,
    setup: Setup,
    /// A frame came out since start or the last flush (logged once each time, for debugging).
    out: bool,
    /// The end-of-stream buffer carried the last frame: the end is reported on the next call.
    end_next: bool,
    /// Last logged output picture size (avoids logcat spam when decoders repeat format changes).
    size: (u32, u32),
}

impl<C: RawCodec> Video<C> {
    /// Over a configured, started codec.
    pub fn new(codec: C, cfg: &DecoderConfig) -> Video<C> {
        Video {
            codec,
            setup: Setup::new(cfg),
            out: false,
            end_next: false,
            size: (0, 0),
        }
    }

    fn frame(&mut self, index: usize, info: &BufferInfo) -> VideoOut {
        let pts = Us(info.pts_us - PTS_BASE);
        if !self.out {
            self.out = true;
            log(&format!("video: first frame {pts}"));
        }
        VideoOut::Frame { index, pts }
    }
}

impl<C: RawCodec + CodecExt> VideoDecoder for Video<C> {
    fn name(&self) -> String {
        self.codec.name()
    }
    fn queue(&mut self, data: &[u8], pts: Us, key: bool) -> Result<bool> {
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
            log(&msg);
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
        if std::mem::take(&mut self.end_next) {
            return Ok(Some(VideoOut::End));
        }
        match self.codec.dequeue(wait.as_micros() as i64)? {
            Output::Buffer { index, info } => {
                if info.flags & BUFFER_FLAG_END_OF_STREAM != 0 {
                    // Some decoders put the last picture in the end-of-stream buffer itself.
                    if info.size > 0 {
                        self.end_next = true;
                        return Ok(Some(self.frame(index, &info)));
                    }
                    self.codec.release(index, None)?;
                    return Ok(Some(VideoOut::End));
                }
                Ok(Some(self.frame(index, &info)))
            }
            Output::FormatChanged => {
                let f = &self.codec;
                let w = f.output_int("width").unwrap_or(0);
                let h = f.output_int("height").unwrap_or(0);
                // The visible part, when the decoder reports a crop.
                let (cl, cr, ct, cb) = (
                    f.output_int("crop-left"),
                    f.output_int("crop-right"),
                    f.output_int("crop-top"),
                    f.output_int("crop-bottom"),
                );
                let (w, h) = match (cl, cr, ct, cb) {
                    (Some(l), Some(r), Some(t), Some(b)) => (r - l + 1, b - t + 1),
                    _ => (w, h),
                };
                let size = (w.max(0) as u32, h.max(0) as u32);
                if size != self.size {
                    self.size = size;
                    log(&format!("video: output {}x{}", size.0, size.1));
                }
                Ok(Some(VideoOut::Format {
                    width: size.0,
                    height: size.1,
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
        self.end_next = false;
        self.setup.flush(&mut self.codec)
    }
    fn set_hdr_static(&mut self, hdr: &coreplayer::media::HdrStatic) -> bool {
        let info = crate::format::hdr_static_info(hdr);
        self.codec.set_hdr_static(&info)
    }
}

pub struct Audio<C> {
    codec: C,
    setup: Setup,
    format: Option<AudioFormat>,
}

impl<C: RawCodec> Audio<C> {
    /// Over a configured, started codec.
    pub fn new(codec: C, cfg: &DecoderConfig) -> Audio<C> {
        Audio {
            codec,
            setup: Setup::new(cfg),
            format: None,
        }
    }
}

impl<C: RawCodec> AudioDecoder for Audio<C> {
    fn name(&self) -> String {
        self.codec.name()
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
                        pts: Us(info.pts_us - PTS_BASE),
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

impl<C: RawCodec> Audio<C> {
    fn read_format(&mut self) {
        let f = &self.codec;
        self.format = Some(AudioFormat {
            // pcm-encoding is absent for 16-bit on older decoders.
            encoding: f.output_int("pcm-encoding").unwrap_or(2),
            sample_rate: f.output_int("sample-rate").unwrap_or(48_000) as u32,
            channels: f.output_int("channel-count").unwrap_or(2) as u16,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fake::Fake;

    impl CodecExt for Fake {}

    struct RecordingCodec {
        inner: Fake,
        hdr: Option<Vec<u8>>,
    }

    impl RawCodec for RecordingCodec {
        fn name(&self) -> String {
            self.inner.name()
        }
        fn queue(&mut self, data: &[u8], pts_us: i64, flags: u32) -> Result<bool> {
            self.inner.queue(data, pts_us, flags)
        }
        fn dequeue(&mut self, timeout_us: i64) -> Result<Output> {
            self.inner.dequeue(timeout_us)
        }
        fn output_int(&self, key: &str) -> Option<i32> {
            self.inner.output_int(key)
        }
        fn output_bytes(&self, index: usize, info: &BufferInfo) -> Vec<u8> {
            self.inner.output_bytes(index, info)
        }
        fn release(&mut self, index: usize, render_at_ns: Option<i64>) -> Result<()> {
            self.inner.release(index, render_at_ns)
        }
        fn flush(&mut self) -> Result<()> {
            self.inner.flush()
        }
    }

    impl CodecExt for RecordingCodec {
        fn set_hdr_static(&mut self, hdr_info: &[u8]) -> bool {
            self.hdr = Some(hdr_info.to_vec());
            true
        }
    }

    fn cfg(csd: bool) -> DecoderConfig {
        DecoderConfig {
            mime: "video/hevc",
            csd: if csd { vec![vec![1, 2, 3]] } else { Vec::new() },
            profile: None,
            video: None,
            audio: None,
            max_input: 1 << 16,
            filters: Vec::new(),
            refs: None,
            label: String::new(),
        }
    }

    const W: Duration = Duration::ZERO;

    /// Everything the decoder gives until it has nothing more, releasing frames as it goes.
    fn drain(v: &mut Video<Fake>) -> Vec<VideoOut> {
        let mut out = Vec::new();
        while let Some(o) = v.dequeue(W).unwrap() {
            if let VideoOut::Frame { index, .. } = o {
                v.release(index, None).unwrap();
            }
            let end = o == VideoOut::End;
            out.push(o);
            if end {
                break;
            }
        }
        out
    }

    fn frames(out: &[VideoOut]) -> Vec<i64> {
        out.iter()
            .filter_map(|o| match o {
                VideoOut::Frame { pts, .. } => Some(pts.0),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn times_at_and_before_zero_survive_the_decoder() {
        let mut v = Video::new(Fake::new(true), &cfg(true));
        for t in [-40_000, 0, 40_000] {
            assert!(v.queue(&[0], Us(t), true).unwrap());
        }
        assert_eq!(frames(&drain(&mut v)), [-40_000, 0, 40_000]);
        assert_eq!(v.codec.swallowed, 0);
    }

    #[test]
    fn the_picture_size_is_the_crop_when_there_is_one() {
        let mut fake = Fake::new(false);
        fake.format.extend([
            ("crop-left", 0),
            ("crop-right", 1919),
            ("crop-top", 0),
            ("crop-bottom", 1079),
        ]);
        fake.format[1].1 = 1088;
        let mut v = Video::new(fake, &cfg(false));
        v.queue(&[0], Us(0), true).unwrap();
        let out = drain(&mut v);
        assert_eq!(
            out[0],
            VideoOut::Format {
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn after_a_flush_the_setup_bytes_go_in_again_first() {
        let mut v = Video::new(Fake::new(true), &cfg(true));
        v.queue(&[0], Us(0), true).unwrap();
        drain(&mut v);
        v.flush().unwrap();
        v.queue(&[0], Us(5_000_000), true).unwrap();
        assert_eq!(frames(&drain(&mut v)), [5_000_000]);
        assert_eq!(v.codec.swallowed, 0);
        let last: Vec<u32> = v.codec.log.iter().rev().take(2).map(|e| e.0).collect();
        assert_eq!(last, [0, BUFFER_FLAG_CODEC_CONFIG]);
    }

    #[test]
    fn a_flush_with_nothing_fed_since_is_skipped() {
        let mut v = Video::new(Fake::new(true), &cfg(true));
        v.flush().unwrap();
        v.flush().unwrap();
        assert_eq!(v.codec.flushes, 0);
        v.queue(&[0], Us(0), true).unwrap();
        v.flush().unwrap();
        v.flush().unwrap();
        assert_eq!(v.codec.flushes, 1);
    }

    #[test]
    fn setup_bytes_wait_for_a_free_input_and_keep_their_place() {
        let mut fake = Fake::new(true);
        fake.inputs = 1;
        let mut v = Video::new(fake, &cfg(true));
        v.queue(&[0], Us(0), true).unwrap();
        drain(&mut v);
        v.flush().unwrap();
        v.codec.inputs = 0;
        assert!(!v.queue(&[0], Us(1), true).unwrap());
        v.codec.inputs = 1;
        // The setup bytes take the one free input; the picture waits.
        assert!(!v.queue(&[0], Us(1), true).unwrap());
        drain(&mut v);
        assert!(v.queue(&[0], Us(1), true).unwrap());
        assert_eq!(frames(&drain(&mut v)), [1]);
    }

    #[test]
    fn the_end_comes_after_a_last_picture_in_the_end_buffer() {
        let mut fake = Fake::new(false);
        fake.eos_carries_frame = true;
        let mut v = Video::new(fake, &cfg(false));
        v.queue(&[0], Us(0), true).unwrap();
        v.queue(&[0], Us(40_000), false).unwrap();
        v.queue_end().unwrap();
        let out = drain(&mut v);
        assert_eq!(frames(&out), [0, 40_000]);
        assert_eq!(out.last(), Some(&VideoOut::End));
    }

    #[test]
    fn an_empty_end_buffer_is_given_back() {
        let mut v = Video::new(Fake::new(false), &cfg(false));
        v.queue(&[0], Us(0), true).unwrap();
        v.queue_end().unwrap();
        assert_eq!(drain(&mut v).last(), Some(&VideoOut::End));
        // All three output buffers are free again: three pictures come out unreleased.
        v.flush().unwrap();
        for t in 1..=3 {
            v.queue(&[0], Us(t), true).unwrap();
        }
        for _ in 1..=3 {
            assert!(matches!(
                v.dequeue(W).unwrap(),
                Some(VideoOut::Frame { .. })
            ));
        }
    }

    #[test]
    fn audio_without_an_encoding_is_16_bit() {
        let mut fake = Fake::new(false);
        fake.format = vec![("sample-rate", 44_100), ("channel-count", 6)];
        let mut a = Audio::new(fake, &cfg(false));
        assert!(a.queue(&[1, 2, 3, 4], Us(0)).unwrap());
        let pcm = a.dequeue(W).unwrap().unwrap();
        assert_eq!((pcm.pts, pcm.data), (Us(0), vec![1, 2, 3, 4]));
        assert_eq!(
            a.format(),
            Some(AudioFormat {
                encoding: 2,
                sample_rate: 44_100,
                channels: 6
            })
        );
        // The buffer went back: the fake would refuse it a second time.
        assert!(a.codec.release(0, None).is_err());
    }

    #[test]
    fn hdr_static_metadata_is_forwarded_as_cta861_bytes() {
        let mut v = Video::new(
            RecordingCodec {
                inner: Fake::new(false),
                hdr: None,
            },
            &cfg(false),
        );
        let hdr = coreplayer::media::HdrStatic {
            primaries: [(0.708, 0.292), (0.17, 0.797), (0.131, 0.046)],
            white: (0.3127, 0.329),
            max_luminance: 1000.0,
            min_luminance: 0.005,
            max_cll: 1000,
            max_fall: 400,
        };
        assert!(v.set_hdr_static(&hdr));
        assert_eq!(v.codec.hdr, Some(crate::format::hdr_static_info(&hdr)));
    }
}
