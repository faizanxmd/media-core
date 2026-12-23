//! The ways a picture track can be decoded.

use super::{profile, DecoderConfig, FilterKind};
use shared::codec::{nal, RefCheck};
use shared::error::{Error, Result};
use shared::media::{Codec, Dovi, Track};

pub fn options(t: &Track) -> Result<Vec<DecoderConfig>> {
    let v = t.video.clone().unwrap_or_default();
    // A compressed picture is never near 3/4 of a byte a pixel; a damaged size can't ask more.
    let pixels = v.width.max(1920) as u64 * v.height.max(1080) as u64;
    let config = |mime, label: &str| DecoderConfig {
        mime,
        csd: Vec::new(),
        profile: None,
        video: Some(v.clone()),
        audio: None,
        max_input: (pixels * 3 / 4).clamp(1 << 20, 64 << 20) as usize,
        filters: Vec::new(),
        refs: None,
        label: label.to_string(),
    };
    // MediaCodec takes the file's setup bytes whole.
    let setup = || match &t.private[..] {
        [] => Vec::new(),
        p => vec![p.to_vec()],
    };
    Ok(match &t.codec {
        Codec::Hevc => {
            let h = nal::parse_hvcc(&t.private)?;
            let length_size = h.length_size;
            let hevc = |mime, label: &str, profile| DecoderConfig {
                csd: vec![nal::annexb(&h.nals)],
                profile: Some(profile),
                filters: vec![FilterKind::AnnexB { length_size }],
                refs: Some(RefCheck::Hevc { layers: h.layers }),
                ..config(mime, label)
            };
            let mut out = Vec::new();
            if let Some(d) = v.dovi {
                let dolby = |label: String, profile| hevc("video/dolby-vision", &label, profile);
                if let Some(p) = dolby_vision_profile(&d) {
                    out.push(dolby(format!("Dolby Vision {}", d.label()), p));
                }
                match d.profile {
                    // It has no plain picture inside: without Dolby Vision its colours are wrong.
                    5 => return Ok(out),
                    // On a TV that only takes 8, it is converted here as it plays.
                    7 => {
                        let label = format!("Dolby Vision 8.1 (from {})", d.label());
                        let mut c = dolby(label, profile::DOLBY_VISION_8);
                        c.filters.insert(0, FilterKind::DoviP7ToP81 { length_size });
                        out.push(c);
                    }
                    _ => {}
                }
            }
            let hdr =
                v.color.is_hdr() || v.hdr.is_some() || v.dovi.is_some_and(|d| d.bl_compat_id == 1);
            let ten_bit = h.profile == 2;
            let profile = match (ten_bit, hdr) {
                (true, true) => profile::HEVC_MAIN10_HDR10,
                (true, false) => profile::HEVC_MAIN10,
                _ => profile::HEVC_MAIN,
            };
            let name = if ten_bit { "HEVC Main 10" } else { "HEVC" };
            let hdr10 = if hdr { " HDR10" } else { "" };
            out.push(hevc("video/hevc", &format!("{name}{hdr10}"), profile));
            out
        }
        Codec::H264 => {
            let a = nal::parse_avcc(&t.private)?;
            vec![DecoderConfig {
                csd: vec![nal::annexb(&a.sps), nal::annexb(&a.pps)],
                // 10-bit and 4:2:2/4:4:4 High profiles need a decoder that lists them; an
                // 8-bit decoder given one shows garbage.
                profile: match a.profile {
                    110 => Some(profile::AVC_HIGH10),
                    122 => Some(profile::AVC_HIGH422),
                    244 => Some(profile::AVC_HIGH444),
                    100.. => Some(profile::AVC_HIGH),
                    _ => None,
                },
                filters: vec![FilterKind::AnnexB {
                    length_size: a.length_size,
                }],
                refs: Some(RefCheck::H264),
                ..config("video/avc", "H.264")
            }]
        }
        Codec::Av1 => vec![DecoderConfig {
            csd: setup(),
            ..config("video/av01", "AV1")
        }],
        Codec::Vp9 => vec![config("video/x-vnd.on2.vp9", "VP9")],
        Codec::Mpeg2 => vec![DecoderConfig {
            csd: setup(),
            ..config("video/mpeg2", "MPEG-2")
        }],
        c => return Err(Error::unsupported(format!("video codec {}", c.label()))),
    })
}

fn dolby_vision_profile(d: &Dovi) -> Option<i32> {
    match d.profile {
        5 => Some(profile::DOLBY_VISION_5),
        7 => Some(profile::DOLBY_VISION_7),
        8 => Some(profile::DOLBY_VISION_8),
        9 => Some(profile::DOLBY_VISION_9),
        _ => None,
    }
}
