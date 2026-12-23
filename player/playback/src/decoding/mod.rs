//! What a decoder has to be told to play a track: each way it can be decoded, best first,
//! and what has to happen to its packets on the way in.
//!
//! The names and numbers are Android's MediaCodec ones, on the Mac too.

pub mod audio;
mod video;

use shared::codec::{dovi, nal, RefCheck};
use shared::error::{Error, Result};
use shared::media::{AudioParams, Kind, Packet, Track, VideoParams};

/// MediaCodecInfo.CodecProfileLevel constants.
pub mod profile {
    pub const AVC_HIGH: i32 = 0x08;
    pub const AVC_HIGH10: i32 = 0x10;
    pub const AVC_HIGH422: i32 = 0x20;
    pub const AVC_HIGH444: i32 = 0x40;
    pub const HEVC_MAIN: i32 = 0x01;
    pub const HEVC_MAIN10: i32 = 0x02;
    pub const HEVC_MAIN10_HDR10: i32 = 0x1000;
    pub const DOLBY_VISION_5: i32 = 0x20;
    pub const DOLBY_VISION_7: i32 = 0x80;
    pub const DOLBY_VISION_8: i32 = 0x100;
    pub const DOLBY_VISION_9: i32 = 0x200;
}

/// Everything needed to configure one decoder.
#[derive(Clone, Debug)]
pub struct DecoderConfig {
    /// MediaCodec MIME type ("video/hevc", "audio/eac3").
    pub mime: &'static str,
    /// Codec-specific data, in csd-0, csd-1, … order.
    pub csd: Vec<Vec<u8>>,
    /// MediaCodec profile constant, when it matters for picking a decoder.
    pub profile: Option<i32>,
    pub video: Option<VideoParams>,
    pub audio: Option<AudioParams>,
    /// Largest input packet expected, so the decoder allocates once.
    pub max_input: usize,
    pub filters: Vec<FilterKind>,
    /// How to tell pictures nothing else refers to (they can be skipped on the way to a seek target).
    pub refs: Option<RefCheck>,
    /// What this option is, for stats ("Dolby Vision 8.1", "HEVC Main 10").
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterKind {
    /// Length-prefixed NAL units to start codes.
    AnnexB { length_size: usize },
    /// Dolby Vision profile 7 to 8.1 (`dovi`): enhancement layer dropped, RPUs rewritten.
    /// `length_size` 0: the packets have start codes. Comes before `AnnexB`.
    DoviP7ToP81 { length_size: usize },
    /// PCM of another shape to 16-bit little-endian, the one shape every raw decoder takes.
    Pcm16 {
        bits: u8,
        big_endian: bool,
        float: bool,
        /// 8-bit samples are signed.
        signed: bool,
    },
}

/// A packet transform between demuxer and decoder.
pub trait Filter: Send {
    fn apply(&mut self, p: &mut Packet) -> Result<()>;
}

struct AnnexB(usize);
impl Filter for AnnexB {
    fn apply(&mut self, p: &mut Packet) -> Result<()> {
        nal::to_annexb(&mut p.data, self.0)
    }
}

struct DoviP81(dovi::P7ToP81);
impl Filter for DoviP81 {
    fn apply(&mut self, p: &mut Packet) -> Result<()> {
        self.0.convert(&mut p.data);
        Ok(())
    }
}

struct Pcm16 {
    bytes: usize,
    big_endian: bool,
    float: bool,
    signed: bool,
}
impl Filter for Pcm16 {
    fn apply(&mut self, p: &mut Packet) -> Result<()> {
        let n = self.bytes;
        if n == 0 || n > 8 {
            return Err(Error::unsupported(format!("{n}-byte PCM samples")));
        }
        let mut out = Vec::with_capacity(p.data.len() / n * 2);
        for s in p.data.chunks_exact(n) {
            let mut b = [0u8; 8];
            // Little-endian into the low bytes.
            for (i, &x) in s.iter().enumerate() {
                b[if self.big_endian { n - 1 - i } else { i }] = x;
            }
            let v: i16 = if self.float {
                let f = match n {
                    4 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
                    8 => f64::from_le_bytes(b),
                    _ => return Err(Error::unsupported(format!("{n}-byte float PCM"))),
                };
                (f.clamp(-1.0, 1.0) * 32767.0) as i16
            } else if n == 1 && self.signed {
                (b[0] as i8 as i16) << 8
            } else if n == 1 {
                ((b[0] as i16) - 128) << 8
            } else {
                // The top two bytes of a signed little-endian sample.
                i16::from_le_bytes([b[n - 2], b[n - 1]])
            };
            out.extend_from_slice(&v.to_le_bytes());
        }
        p.data = out;
        Ok(())
    }
}

pub fn build_filters(kinds: &[FilterKind]) -> Vec<Box<dyn Filter>> {
    kinds
        .iter()
        .map(|k| match *k {
            FilterKind::AnnexB { length_size } => Box::new(AnnexB(length_size)) as Box<dyn Filter>,
            FilterKind::DoviP7ToP81 { length_size } => {
                Box::new(DoviP81(dovi::P7ToP81::new(length_size)))
            }
            FilterKind::Pcm16 {
                bits,
                big_endian,
                float,
                signed,
            } => Box::new(Pcm16 {
                bytes: (bits as usize).div_ceil(8),
                big_endian,
                float,
                signed,
            }),
        })
        .collect()
}

/// The ways `t` can be decoded, best first. Empty for subtitles (`subtitles`).
pub fn options(t: &Track) -> Result<Vec<DecoderConfig>> {
    match t.kind {
        Kind::Video => video::options(t),
        Kind::Audio => audio::options(t),
        Kind::Subtitle => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::bytes::FileSource;
    use shared::container;
    use std::sync::Arc;

    #[test]
    fn pcm_to_16_bit() {
        let run = |bits, big_endian, float, data: Vec<u8>| {
            let mut f = build_filters(&[FilterKind::Pcm16 {
                bits,
                big_endian,
                float,
                signed: big_endian && bits == 8,
            }]);
            let mut p = Packet {
                track: 0,
                pts: shared::time::Us::ZERO,
                dts: None,
                duration: None,
                key: true,
                data,
                pos: 0,
            };
            f[0].apply(&mut p).unwrap();
            p.data
        };
        // 24-bit 0x123456 little- and big-endian; -1.0 and 0.5 as float.
        assert_eq!(run(24, false, false, vec![0x56, 0x34, 0x12]), [0x34, 0x12]);
        assert_eq!(run(24, true, false, vec![0x12, 0x34, 0x56]), [0x34, 0x12]);
        let mut fl = (-1.0f32).to_le_bytes().to_vec();
        fl.extend_from_slice(&0.5f32.to_le_bytes());
        assert_eq!(run(32, false, true, fl), [0x01, 0x80, 0xFF, 0x3F]);
        assert_eq!(run(8, false, false, vec![0x80, 0xFF]), [0, 0, 0, 0x7F]);
        // Signed 8-bit (MOV's twos): 0x80 is the most negative, 0x7F the most positive.
        assert_eq!(run(8, true, false, vec![0x80, 0x7F]), [0, 0x80, 0, 0x7F]);
    }

    /// Uncompressed sound in MOV, as cameras and editors write it: 1 s of a 440 Hz tone at 1/8
    /// of full scale, 8 kHz mono, in each shape. It must come out as that tone, not noise.
    #[test]
    fn every_kind_of_mov_pcm_comes_out_as_the_tone() {
        for kind in ["sowt", "twos", "s8", "in24le", "fl32le"] {
            let mut d = {
                let file = FileSource::open(format!("{}/pcm-{kind}.mov", testing::CLIPS).as_ref());
                container::open(Arc::new(file.unwrap())).unwrap()
            };
            let track = d.info().tracks[0].clone();
            let cfg = options(&track).unwrap().remove(0);
            let mut filters = build_filters(&cfg.filters);
            let mut pcm: Vec<i16> = Vec::new();
            loop {
                let mut p = match d.read() {
                    Ok(p) => p,
                    Err(Error::Eof) => break,
                    Err(e) => panic!("{kind}: {e}"),
                };
                for f in filters.iter_mut() {
                    f.apply(&mut p).unwrap();
                }
                pcm.extend(
                    p.data
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| i16::from_le_bytes(*b)),
                );
            }
            assert_eq!(pcm.len(), 8000, "{kind}");
            let peak = pcm.iter().map(|v| v.unsigned_abs()).max().unwrap();
            assert!((3500..4600).contains(&peak), "{kind}: peak {peak}");
            let crossings = pcm.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
            assert!(
                (870..890).contains(&crossings),
                "{kind}: {crossings} crossings"
            );
        }
    }
}
