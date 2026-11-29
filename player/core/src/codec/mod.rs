//! From a track to what a hardware decoder needs.
//!
//! `options(track)` lists the ways a track can be decoded, best first. Dolby Vision 8.1 comes
//! back as [Dolby Vision, plain HEVC]: a TV with a DV decoder takes the first, any other screen
//! still plays the HDR10 base layer. The platform takes the first option it has a decoder
//! for, so "can this play?" has one answer, decided in one place.
//!
//! Each option carries the packet filters it needs (`Filter`), applied between demuxer and
//! decoder: start codes for H.264/HEVC, and in future the Dolby Vision profile 7 rewrite.

pub mod audio;
pub mod nal;

use crate::error::{Error, Result};
use crate::media::{AudioParams, Codec, Dovi, Kind, Packet, Track, VideoParams};

/// Everything needed to configure one decoder.
#[derive(Clone, Debug)]
pub struct DecoderConfig {
    /// MediaCodec MIME type ("video/hevc", "audio/eac3").
    pub mime: &'static str,
    /// Codec-specific data, in csd-0, csd-1, … order.
    pub csd: Vec<Vec<u8>>,
    /// MediaCodec profile and level constants, when they matter for picking a decoder.
    pub profile: Option<i32>,
    pub level: Option<i32>,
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
    Hevc,
}

impl RefCheck {
    /// True when this start-code access unit is a picture no other picture uses as a reference:
    /// decoding it only matters if it is shown.
    pub fn droppable(self, au: &[u8]) -> bool {
        for (s, e) in nal::split_annexb(au) {
            if s >= e {
                continue;
            }
            let h = au[s];
            match self {
                RefCheck::H264 => {
                    let kind = h & 0x1F;
                    if kind == 1 || kind == 5 {
                        return kind == 1 && (h >> 5) & 3 == 0;
                    }
                }
                RefCheck::Hevc => {
                    let kind = (h >> 1) & 0x3F;
                    if kind <= 31 {
                        // VCL: even types below 16 are sub-layer non-reference pictures.
                        return kind < 16 && kind % 2 == 0;
                    }
                }
            }
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterKind {
    /// Length-prefixed NAL units to start codes.
    AnnexB { length_size: usize },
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

pub fn build_filters(kinds: &[FilterKind]) -> Vec<Box<dyn Filter>> {
    kinds
        .iter()
        .map(|k| match *k {
            FilterKind::AnnexB { length_size } => Box::new(AnnexB(length_size)) as Box<dyn Filter>,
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
const HEVC_PROFILE_MAIN: i32 = 0x01;
const HEVC_PROFILE_MAIN10: i32 = 0x02;
const HEVC_PROFILE_MAIN10_HDR10: i32 = 0x1000;
const DV_PROFILE_DVHE_STN: i32 = 0x20; // profile 5
const DV_PROFILE_DVHE_DTB: i32 = 0x80; // profile 7
const DV_PROFILE_DVHE_ST: i32 = 0x100; // profile 8
const DV_PROFILE_DVAV_SE: i32 = 0x200; // profile 9

fn video(t: &Track) -> Result<Vec<DecoderConfig>> {
    let v = t.video.clone().unwrap_or_default();
    let max_input = (v.width.max(1920) as usize * v.height.max(1080) as usize * 3 / 4).max(1 << 20);
    let refs = match t.codec {
        Codec::H264 => Some(RefCheck::H264),
        Codec::Hevc => Some(RefCheck::Hevc),
        _ => None,
    };
    let base = |mime, csd, profile, label: String, filters| DecoderConfig {
        mime,
        csd,
        profile,
        level: None,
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
            let mut c = base("video/hevc", csd, Some(profile), label, filters);
            c.level = Some(hevc_level(h.level, h.tier));
            out.push(c);
            Ok(out)
        }
        Codec::H264 => {
            let a = nal::parse_avcc(&t.private)?;
            let csd = vec![nal::annexb(&a.sps), nal::annexb(&a.pps)];
            let filters = vec![FilterKind::AnnexB {
                length_size: a.length_size,
            }];
            let profile = if a.profile >= 100 {
                Some(AVC_PROFILE_HIGH)
            } else {
                None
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
        // DolbyVisionLevelHd24 = 1, each level up doubles.
        level: (d.level > 0).then(|| 1i32 << (d.level.min(13) - 1)),
        video: Some(v.clone()),
        audio: None,
        max_input,
        filters,
        refs: None,
        label: format!("Dolby Vision {}", d.label()),
    })
}

/// hvcC general_level_idc (30 × level) to MediaCodec's HEVC level constant.
fn hevc_level(idc: u8, high_tier: bool) -> i32 {
    // Main tier levels are 1, 4, 16, …; high tier the next bit up.
    let rank = match idc {
        0..=30 => 0,
        31..=60 => 1,
        61..=63 => 2,
        64..=90 => 3,
        91..=93 => 4,
        94..=120 => 5,
        121..=123 => 6,
        124..=150 => 7,
        151..=153 => 8,
        154..=156 => 9,
        157..=180 => 10,
        181..=183 => 11,
        _ => 12,
    };
    let main = 1i32 << (2 * rank);
    if high_tier {
        main << 1
    } else {
        main
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_non_reference_pictures() {
        // HEVC TRAIL_N (type 0) is droppable, TRAIL_R (type 1) is not; a leading SEI is skipped.
        let au = |t: u8| vec![0, 0, 0, 1, 39 << 1, 1, 0xAA, 0, 0, 0, 1, t << 1, 1, 0xBB];
        assert!(RefCheck::Hevc.droppable(&au(0)));
        assert!(!RefCheck::Hevc.droppable(&au(1)));
        // H.264: non-IDR slice with nal_ref_idc 0 is droppable.
        assert!(RefCheck::H264.droppable(&[0, 0, 0, 1, 0x01, 0x88]));
        assert!(!RefCheck::H264.droppable(&[0, 0, 0, 1, 0x41, 0x88]));
    }

    #[test]
    fn hevc_levels() {
        assert_eq!(hevc_level(153, false), 0x10000); // Level 5.1 main
        assert_eq!(hevc_level(150, true), 0x8000); // Level 5 high
        assert_eq!(hevc_level(120, false), 0x400); // Level 4
    }
}
