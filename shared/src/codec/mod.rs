//! From a track to what a hardware decoder needs.
//!
//! `options(track)` lists the ways a track can be decoded, best first. Dolby Vision 8.1 comes
//! back as [Dolby Vision, plain HEVC]: a TV with a DV decoder takes the first, any other screen
//! still plays the HDR10 base layer. The platform takes the first option it has a decoder
//! for, so "can this play?" has one answer, decided in one place.
//!
//! Each option carries the packet filters it needs (`Filter`), applied between demuxer and
//! decoder: start codes for H.264/HEVC, and the Dolby Vision profile 7 to 8.1 rewrite.
//!
//! A `core://` server can change a track on its side (`Transform`): Dolby Vision 7 to 8.1,
//! or sound the device can't play decoded to PCM. The player then sees the track as it will
//! arrive, and decodes it as such.

pub mod audio;
pub mod dovi;
pub mod nal;

use crate::error::{Error, Result};
use crate::media::{AudioParams, Codec, Dovi, Kind, Packet, Track, VideoParams};

/// A change a `core://` server makes to a track as it sends it (`ClientMsg::Transform`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transform {
    /// Dolby Vision profile 7 sent as 8.1: no enhancement layer, RPUs rewritten.
    DoviP81,
    /// Sound decoded on the server and sent as 16-bit little-endian PCM (`pcm_params`).
    AudioPcm,
    /// `AudioPcm` mixed down to at most this many channels (`pcm_params_max`): for a device
    /// whose output takes no more, so the server sends a quarter of 7.1's bytes as stereo.
    AudioPcmMax(u16),
}

impl Transform {
    /// Wire value (`AudioPcmMax` is followed on the wire by its channel count).
    pub fn code(self) -> u8 {
        match self {
            Transform::DoviP81 => 1,
            Transform::AudioPcm => 2,
            Transform::AudioPcmMax(_) => 3,
        }
    }

    /// The transform of a wire value; `arg` is the byte after it, for the codes that take one.
    pub fn from_code(c: u8, arg: Option<u8>) -> Option<Transform> {
        match c {
            1 => Some(Transform::DoviP81),
            2 => Some(Transform::AudioPcm),
            3 => arg
                .filter(|&n| n > 0)
                .map(|n| Transform::AudioPcmMax(n as u16)),
            _ => None,
        }
    }

    /// The most channels decoded sound comes in, for the sound transforms.
    pub fn max_channels(self) -> Option<u16> {
        match self {
            Transform::DoviP81 => None,
            Transform::AudioPcm => Some(8),
            Transform::AudioPcmMax(n) => Some(n),
        }
    }

    /// Whether this can be done to `t`.
    pub fn applies(self, t: &Track) -> bool {
        match self {
            Transform::DoviP81 => {
                t.codec == Codec::Hevc
                    && t.video
                        .as_ref()
                        .and_then(|v| v.dovi)
                        .is_some_and(|d| d.profile == 7)
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                t.kind == Kind::Audio && audio::server_decodable(t)
            }
        }
    }

    /// `t` as it arrives once transformed.
    pub fn apply_to(self, t: &mut Track) {
        match self {
            Transform::DoviP81 => {
                if let Some(d) = t.video.as_mut().and_then(|v| v.dovi.as_mut()) {
                    d.profile = 8;
                    d.el = false;
                    d.bl_compat_id = 1;
                }
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                let max = self.max_channels().unwrap_or(8);
                let a = pcm_params_max(&t.audio.clone().unwrap_or_default(), max);
                t.codec = Codec::Pcm {
                    bits: 16,
                    big_endian: false,
                    float: false,
                    signed: true,
                };
                t.codec_id = "A_PCM/INT/LIT".into();
                t.private = std::sync::Arc::from(Vec::new());
                t.audio = Some(a);
            }
        }
    }
}

/// The PCM a server decodes a sound track to: its own rate up to 48 kHz (48 kHz above, or
/// when unknown), and mono, stereo, 5.1 or 7.1, the layouts every output takes in the same
/// channel order (FL FR FC LFE BL BR SL SR).
pub fn pcm_params(a: &AudioParams) -> AudioParams {
    pcm_params_max(a, 8)
}

/// `pcm_params` for an output that takes at most `max` channels: more are mixed down to the
/// largest of those layouts that fits (5.1 for six or seven, stereo for two to five; one
/// stays mono). Fewer are never mixed up.
pub fn pcm_params_max(a: &AudioParams, max: u16) -> AudioParams {
    let sample_rate = match a.sample_rate {
        0 => 48_000,
        r if r > 48_000 => 48_000,
        r => r,
    };
    let channels = match a.channels {
        0 | 2 => 2,
        1 => 1,
        3..=6 => 6,
        _ => 8,
    };
    let channels = match max {
        0 | 8.. => channels,
        6 | 7 => channels.min(6),
        _ => channels.min(2),
    };
    AudioParams {
        sample_rate,
        channels,
        bits: 16,
    }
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
pub enum RefCheck {
    H264,
    /// `layers`: the stream's temporal layers, from its hvcC (0 when it doesn't say).
    Hevc {
        layers: u8,
    },
}

impl RefCheck {
    /// True when this start-code access unit is a picture no other picture uses as a reference:
    /// decoding it only matters if it is shown.
    pub fn droppable(self, au: &[u8]) -> bool {
        nal::split_annexb(au)
            .into_iter()
            .find_map(|(s, e)| self.vcl(au, s, e))
            .unwrap_or(false)
    }

    /// `droppable` for a packet as the container holds it: NAL units with `length_size`-byte
    /// lengths (MP4, Matroska), or start codes (an Annex B stream in Matroska). The lengths are
    /// tried first and must cover the packet exactly; whatever reads as neither is kept.
    pub fn droppable_packet(self, au: &[u8], length_size: usize) -> bool {
        if let Some(nals) = nal::split_length_prefixed(au, length_size) {
            return nals
                .into_iter()
                .find_map(|(s, e)| self.vcl(au, s, e))
                .unwrap_or(false);
        }
        self.droppable(au)
    }

    /// For the NAL unit at `au[s..e]`: None when it is no picture slice, else whether the
    /// picture it starts is free to drop.
    fn vcl(self, au: &[u8], s: usize, e: usize) -> Option<bool> {
        if s >= e {
            return None;
        }
        let h = au[s];
        match self {
            RefCheck::H264 => {
                let kind = h & 0x1F;
                (kind == 1 || kind == 5).then_some(kind == 1 && (h >> 5) & 3 == 0)
            }
            RefCheck::Hevc { layers } => {
                let kind = (h >> 1) & 0x3F;
                // VCL: even types below 16 are sub-layer non-reference pictures. Only within
                // their own layer: a higher layer's pictures may still use them, so only the
                // top layer's are free to skip.
                (kind <= 31).then(|| {
                    let tid = au.get(s + 1).map_or(0, |b| (b & 7).saturating_sub(1));
                    let top = layers.checked_sub(1).is_some_and(|top| tid == top);
                    kind < 16 && kind.is_multiple_of(2) && top
                })
            }
        }
    }

    /// How to tell the droppable pictures of track `t` as its container holds them: the check
    /// and the NAL length size (0: start codes). None when its pictures can't be told apart.
    pub fn for_track(t: &Track) -> Option<(RefCheck, usize)> {
        let opt = options(t).ok()?.into_iter().next()?;
        let refs = opt.refs?;
        let len = opt
            .filters
            .iter()
            .find_map(|f| match f {
                FilterKind::AnnexB { length_size } => Some(*length_size),
                _ => None,
            })
            .unwrap_or(0);
        Some((refs, len))
    }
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

/// The ways `t` can be decoded, best first. Empty for subtitles (decoded in `subtitle`).
pub fn options(t: &Track) -> Result<Vec<DecoderConfig>> {
    match t.kind {
        Kind::Video => video(t),
        Kind::Audio => audio::options(t),
        Kind::Subtitle => Ok(Vec::new()),
    }
}

// MediaCodecInfo.CodecProfileLevel constants.
const AVC_PROFILE_HIGH: i32 = 0x08;
const AVC_PROFILE_HIGH10: i32 = 0x10;
const AVC_PROFILE_HIGH422: i32 = 0x20;
const AVC_PROFILE_HIGH444: i32 = 0x40;
const HEVC_PROFILE_MAIN: i32 = 0x01;
const HEVC_PROFILE_MAIN10: i32 = 0x02;
const HEVC_PROFILE_MAIN10_HDR10: i32 = 0x1000;
const DV_PROFILE_DVHE_STN: i32 = 0x20; // profile 5
const DV_PROFILE_DVHE_DTB: i32 = 0x80; // profile 7
const DV_PROFILE_DVHE_ST: i32 = 0x100; // profile 8
const DV_PROFILE_DVAV_SE: i32 = 0x200; // profile 9

fn video(t: &Track) -> Result<Vec<DecoderConfig>> {
    let v = t.video.clone().unwrap_or_default();
    // A compressed picture is never near 3/4 of a byte a pixel; a damaged size can't ask more.
    let pixels = v.width.max(1920) as u64 * v.height.max(1080) as u64;
    let max_input = (pixels * 3 / 4).clamp(1 << 20, 64 << 20) as usize;
    let refs = match t.codec {
        Codec::H264 => Some(RefCheck::H264),
        Codec::Hevc => Some(RefCheck::Hevc {
            // hvcC: numTemporalLayers, bits 3-5 of byte 21.
            layers: match &t.private[..] {
                [1, rest @ ..] if rest.len() >= 22 => (rest[20] >> 3) & 7,
                _ => 0,
            },
        }),
        _ => None,
    };
    let base = |mime, csd, profile, label: String, filters| DecoderConfig {
        mime,
        csd,
        profile,
        video: Some(v.clone()),
        audio: None,
        max_input,
        filters,
        refs,
        label,
    };
    match &t.codec {
        Codec::Hevc => {
            let h = nal::parse_hvcc(&t.private)?;
            let csd = vec![nal::annexb(&h.nals)];
            let filters = vec![FilterKind::AnnexB {
                length_size: h.length_size,
            }];
            let hdr =
                v.color.is_hdr() || v.hdr.is_some() || v.dovi.is_some_and(|d| d.bl_compat_id == 1);
            let profile = match (h.profile, hdr) {
                (2, true) => HEVC_PROFILE_MAIN10_HDR10,
                (2, false) => HEVC_PROFILE_MAIN10,
                _ => HEVC_PROFILE_MAIN,
            };
            let name = if h.profile == 2 {
                "HEVC Main 10"
            } else {
                "HEVC"
            };
            let mut out = Vec::new();
            if let Some(d) = v.dovi {
                if let Some(mut c) = dolby_vision(&d, csd.clone(), filters.clone(), &v, max_input) {
                    c.refs = refs;
                    out.push(c);
                }
                // Profile 7 on a TV that only takes 8: converted here as it plays.
                if d.profile == 7 {
                    let p81 = Dovi {
                        profile: 8,
                        el: false,
                        bl_compat_id: 1,
                        ..d
                    };
                    let mut f = vec![FilterKind::DoviP7ToP81 {
                        length_size: h.length_size,
                    }];
                    f.extend(filters.iter().copied());
                    if let Some(mut c) = dolby_vision(&p81, csd.clone(), f, &v, max_input) {
                        c.refs = refs;
                        c.label = format!("Dolby Vision 8.1 (from {})", d.label());
                        out.push(c);
                    }
                }
            }
            // Profile 5 has no backward-compatible base layer: without DV it would show wrong colours.
            if v.dovi.is_some_and(|d| d.profile == 5) {
                return Ok(out);
            }
            let label = if hdr {
                format!("{name} HDR10")
            } else {
                name.to_string()
            };
            out.push(base("video/hevc", csd, Some(profile), label, filters));
            Ok(out)
        }
        Codec::H264 => {
            let a = nal::parse_avcc(&t.private)?;
            let csd = vec![nal::annexb(&a.sps), nal::annexb(&a.pps)];
            let filters = vec![FilterKind::AnnexB {
                length_size: a.length_size,
            }];
            // 10-bit and 4:2:2/4:4:4 High profiles need a decoder that lists them; an 8-bit
            // decoder given one shows garbage.
            let profile = match a.profile {
                110 => Some(AVC_PROFILE_HIGH10),
                122 => Some(AVC_PROFILE_HIGH422),
                244 => Some(AVC_PROFILE_HIGH444),
                100.. => Some(AVC_PROFILE_HIGH),
                _ => None,
            };
            Ok(vec![base(
                "video/avc",
                csd,
                profile,
                "H.264".into(),
                filters,
            )])
        }
        Codec::Av1 => {
            // CodecPrivate is the av1C record, which MediaCodec takes whole as csd-0.
            let csd = if t.private.is_empty() {
                Vec::new()
            } else {
                vec![t.private.to_vec()]
            };
            Ok(vec![base(
                "video/av01",
                csd,
                None,
                "AV1".into(),
                Vec::new(),
            )])
        }
        Codec::Vp9 => Ok(vec![base(
            "video/x-vnd.on2.vp9",
            Vec::new(),
            None,
            "VP9".into(),
            Vec::new(),
        )]),
        Codec::Mpeg2 => {
            let csd = if t.private.is_empty() {
                Vec::new()
            } else {
                vec![t.private.to_vec()]
            };
            Ok(vec![base(
                "video/mpeg2",
                csd,
                None,
                "MPEG-2".into(),
                Vec::new(),
            )])
        }
        c => Err(Error::unsupported(format!("video codec {}", c.label()))),
    }
}

fn dolby_vision(
    d: &Dovi,
    csd: Vec<Vec<u8>>,
    filters: Vec<FilterKind>,
    v: &VideoParams,
    max_input: usize,
) -> Option<DecoderConfig> {
    let profile = match d.profile {
        5 => DV_PROFILE_DVHE_STN,
        7 => DV_PROFILE_DVHE_DTB,
        8 => DV_PROFILE_DVHE_ST,
        9 => DV_PROFILE_DVAV_SE,
        _ => return None,
    };
    Some(DecoderConfig {
        mime: "video/dolby-vision",
        csd,
        profile: Some(profile),
        video: Some(v.clone()),
        audio: None,
        max_input,
        filters,
        refs: None,
        label: format!("Dolby Vision {}", d.label()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_is_mixed_down_only_past_what_the_output_takes() {
        let a = |ch| AudioParams {
            sample_rate: 96_000,
            channels: ch,
            bits: 24,
        };
        let ch = |src, max| pcm_params_max(&a(src), max).channels;
        // No cap (or 8): the layouts as before.
        for (src, want) in [(1, 1), (2, 2), (6, 6), (8, 8), (5, 6), (7, 8)] {
            assert_eq!(ch(src, 8), want, "{src} ch");
            assert_eq!(ch(src, 0), want, "{src} ch, no cap");
            assert_eq!(pcm_params(&a(src)).channels, want);
        }
        // A stereo output: everything wider comes as stereo; mono stays mono.
        for (src, want) in [(1, 1), (2, 2), (6, 2), (8, 2)] {
            assert_eq!(ch(src, 2), want, "{src} ch to stereo");
        }
        // A 5.1 output: 7.1 to 5.1, nothing mixed up.
        for (src, want) in [(2, 2), (6, 6), (8, 6)] {
            assert_eq!(ch(src, 6), want, "{src} ch to 5.1");
        }
        // The rate is capped as ever.
        assert_eq!(pcm_params_max(&a(8), 2).sample_rate, 48_000);
        // And the track says so once changed.
        let mut t = Track {
            id: 1,
            kind: Kind::Audio,
            codec: Codec::TrueHd,
            codec_id: "A_TRUEHD".into(),
            private: std::sync::Arc::from(Vec::new()),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(a(8)),
        };
        assert!(Transform::AudioPcmMax(2).applies(&t));
        Transform::AudioPcmMax(2).apply_to(&mut t);
        assert_eq!(t.audio.unwrap().channels, 2);
        assert_eq!(
            Transform::from_code(3, Some(2)),
            Some(Transform::AudioPcmMax(2))
        );
        assert_eq!(Transform::from_code(3, None), None);
        assert_eq!(Transform::from_code(2, None), Some(Transform::AudioPcm));
    }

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
                pts: crate::time::Us::ZERO,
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

    #[test]
    fn finds_non_reference_pictures() {
        // HEVC TRAIL_N (type 0) is droppable, TRAIL_R (type 1) is not; a leading SEI is skipped.
        let au = |t: u8| vec![0, 0, 0, 1, 39 << 1, 1, 0xAA, 0, 0, 0, 1, t << 1, 1, 0xBB];
        let one = RefCheck::Hevc { layers: 1 };
        assert!(one.droppable(&au(0)));
        assert!(!one.droppable(&au(1)));
        // Two temporal layers: a TRAIL_N in layer 0 may be what layer 1 refers to.
        let in_layer = |t: u8, tid: u8| vec![0, 0, 0, 1, t << 1, tid + 1, 0xBB];
        let two = RefCheck::Hevc { layers: 2 };
        assert!(!two.droppable(&in_layer(0, 0)));
        assert!(two.droppable(&in_layer(0, 1)));
        // Not said: nothing is skipped.
        assert!(!RefCheck::Hevc { layers: 0 }.droppable(&au(0)));
        // H.264: non-IDR slice with nal_ref_idc 0 is droppable.
        assert!(RefCheck::H264.droppable(&[0, 0, 0, 1, 0x01, 0x88]));
        assert!(!RefCheck::H264.droppable(&[0, 0, 0, 1, 0x41, 0x88]));
    }

    #[test]
    fn finds_non_reference_pictures_in_container_packets() {
        // Length-prefixed (4 bytes): an SEI, then the slice.
        let lp = |t: u8| vec![0, 0, 0, 3, 39 << 1, 1, 0xAA, 0, 0, 0, 3, t << 1, 1, 0xBB];
        let one = RefCheck::Hevc { layers: 1 };
        assert!(one.droppable_packet(&lp(0), 4));
        assert!(!one.droppable_packet(&lp(1), 4));
        // H.264 with 2-byte lengths.
        assert!(RefCheck::H264.droppable_packet(&[0, 2, 0x01, 0x88], 2));
        assert!(!RefCheck::H264.droppable_packet(&[0, 2, 0x41, 0x88], 2));
        assert!(!RefCheck::H264.droppable_packet(&[0, 2, 0x65, 0x88], 2));
        // Start codes in a container (lengths that don't add up): read as Annex B.
        assert!(RefCheck::H264.droppable_packet(&[0, 0, 0, 1, 0x01, 0x88], 4));
        assert!(!RefCheck::H264.droppable_packet(&[0, 0, 0, 1, 0x41, 0x88], 4));
        // Garbage is kept.
        assert!(!RefCheck::H264.droppable_packet(&[9, 9, 9], 4));
    }
}
