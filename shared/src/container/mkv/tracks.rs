//! Matroska `Tracks`: one `TrackEntry` per stream, turned into the player's `Track`.

use super::ebml::{self, children, Element};
use super::ids::*;
use crate::bytes::Reader;
use crate::codec::{audio::aac_config, headers};
use crate::error::Result;
use crate::media::*;
use crate::time::Us;
use std::sync::Arc;

/// What the demuxer needs per track beyond the public `Track`.
#[derive(Clone, Debug, Default)]
pub struct Extra {
    /// The number blocks use to name this track.
    pub number: u64,
    /// Bytes stripped from every frame ("header stripping"), to put back in front.
    pub strip: Option<Vec<u8>>,
    /// Every frame is zlib-compressed (mkvmerge does this to subtitle tracks).
    pub zlib: bool,
    /// Frame duration, for laced audio.
    pub default_duration: Option<Us>,
    pub encrypted: bool,
}

#[derive(Default)]
struct Raw {
    number: u64,
    kind: u64,
    enabled: bool,
    default: bool,
    forced: bool,
    hearing_impaired: bool,
    commentary: bool,
    name: String,
    language: String,
    language_bcp47: String,
    codec_id: String,
    private: Vec<u8>,
    default_duration_ns: u64,
    video: Option<VideoParams>,
    audio: Option<AudioParams>,
    /// SamplingFrequency as written: for HE-AAC, the core's rate (half the real one).
    core_rate: u32,
    strip: Option<Vec<u8>>,
    zlib: bool,
    encrypted: bool,
    dovi: Option<Dovi>,
}

pub fn parse(r: &mut Reader, tracks: &Element) -> Result<Vec<(Track, Extra)>> {
    let mut out = Vec::new();
    children(r, tracks, |r, e| {
        if e.id == TRACK_ENTRY {
            let raw = entry(r, e)?;
            if let Some(t) = build(raw, out.len() as TrackId) {
                out.push(t);
            }
        }
        Ok(())
    })?;
    Ok(out)
}

fn entry(r: &mut Reader, te: &Element) -> Result<Raw> {
    let mut t = Raw {
        enabled: true,
        default: true,
        language: "eng".into(),
        ..Default::default()
    };
    children(r, te, |r, e| {
        match e.id {
            TRACK_NUMBER => t.number = ebml::uint(r, e)?,
            TRACK_TYPE => t.kind = ebml::uint(r, e)?,
            FLAG_ENABLED => t.enabled = ebml::uint(r, e)? != 0,
            FLAG_DEFAULT => t.default = ebml::uint(r, e)? != 0,
            FLAG_FORCED => t.forced = ebml::uint(r, e)? != 0,
            FLAG_HEARING_IMPAIRED => t.hearing_impaired = ebml::uint(r, e)? != 0,
            FLAG_COMMENTARY => t.commentary = ebml::uint(r, e)? != 0,
            NAME => t.name = ebml::string(r, e)?,
            LANGUAGE => t.language = ebml::string(r, e)?,
            LANGUAGE_BCP47 => t.language_bcp47 = ebml::string(r, e)?,
            CODEC_ID => t.codec_id = ebml::string(r, e)?,
            CODEC_PRIVATE => t.private = ebml::bytes(r, e)?,
            DEFAULT_DURATION => t.default_duration_ns = ebml::uint(r, e)?,
            VIDEO => t.video = Some(video(r, e)?),
            AUDIO => {
                let (a, core) = audio(r, e)?;
                t.audio = Some(a);
                t.core_rate = core;
            }
            CONTENT_ENCODINGS => encodings(r, e, &mut t)?,
            BLOCK_ADDITION_MAPPING => {
                let mut kind = 0u64;
                let mut extra = Vec::new();
                children(r, e, |r, e| {
                    match e.id {
                        BLOCK_ADD_ID_TYPE => kind = ebml::uint(r, e)?,
                        BLOCK_ADD_ID_EXTRA_DATA => extra = ebml::bytes(r, e)?,
                        _ => {}
                    }
                    Ok(())
                })?;
                // 'dvcC' (profiles ≤ 7) or 'dvvC' (profile 8 and up).
                if kind == 0x6476_6343 || kind == 0x6476_7643 {
                    t.dovi = Dovi::parse(&extra);
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(t)
}

fn video(r: &mut Reader, ve: &Element) -> Result<VideoParams> {
    let mut v = VideoParams::default();
    let (mut dw, mut dh, mut unit) = (0u64, 0u64, 0u64);
    let (mut crop_top, mut crop_bottom, mut crop_left, mut crop_right) = (0u64, 0u64, 0u64, 0u64);
    children(r, ve, |r, e| {
        match e.id {
            PIXEL_WIDTH => v.width = ebml::uint(r, e)? as u32,
            PIXEL_HEIGHT => v.height = ebml::uint(r, e)? as u32,
            PIXEL_CROP_BOTTOM => crop_bottom = ebml::uint(r, e)?,
            PIXEL_CROP_TOP => crop_top = ebml::uint(r, e)?,
            PIXEL_CROP_LEFT => crop_left = ebml::uint(r, e)?,
            PIXEL_CROP_RIGHT => crop_right = ebml::uint(r, e)?,
            DISPLAY_WIDTH => dw = ebml::uint(r, e)?,
            DISPLAY_HEIGHT => dh = ebml::uint(r, e)?,
            DISPLAY_UNIT => unit = ebml::uint(r, e)?,
            COLOUR => colour(r, e, &mut v)?,
            _ => {}
        }
        Ok(())
    })?;
    // DisplayUnit 0 is pixels; only then do the numbers mean an aspect we can use.
    if unit == 0 && dw > 0 && dh > 0 && (dw as u32, dh as u32) != (v.width, v.height) {
        v.display = Some((dw as u32, dh as u32));
    } else if dw == 0 && dh == 0 && (crop_top | crop_bottom | crop_left | crop_right) != 0 {
        let cw = (v.width as u64).saturating_sub(crop_left.saturating_add(crop_right));
        let ch = (v.height as u64).saturating_sub(crop_top.saturating_add(crop_bottom));
        if cw > 0 && ch > 0 && cw * v.height as u64 != ch * v.width as u64 {
            v.display = Some((cw as u32, ch as u32));
        }
    }
    Ok(v)
}

fn colour(r: &mut Reader, ce: &Element, v: &mut VideoParams) -> Result<()> {
    let mut hdr = HdrStatic::default();
    let mut has_hdr = false;
    children(r, ce, |r, e| {
        match e.id {
            MATRIX_COEFFICIENTS => v.color.matrix = ebml::uint(r, e)? as u8,
            RANGE => v.color.range = ebml::uint(r, e)? as u8,
            TRANSFER_CHARACTERISTICS => v.color.transfer = ebml::uint(r, e)? as u8,
            PRIMARIES => v.color.primaries = ebml::uint(r, e)? as u8,
            MAX_CLL => {
                hdr.max_cll = ebml::uint(r, e)? as u16;
                has_hdr = true
            }
            MAX_FALL => {
                hdr.max_fall = ebml::uint(r, e)? as u16;
                has_hdr = true
            }
            MASTERING_METADATA => {
                has_hdr = true;
                children(r, e, |r, e| {
                    let f = ebml::float(r, e).unwrap_or(0.0) as f32;
                    match e.id {
                        PRIMARY_R_X => hdr.primaries[0].0 = f,
                        PRIMARY_R_Y => hdr.primaries[0].1 = f,
                        PRIMARY_G_X => hdr.primaries[1].0 = f,
                        PRIMARY_G_Y => hdr.primaries[1].1 = f,
                        PRIMARY_B_X => hdr.primaries[2].0 = f,
                        PRIMARY_B_Y => hdr.primaries[2].1 = f,
                        WHITE_X => hdr.white.0 = f,
                        WHITE_Y => hdr.white.1 = f,
                        LUMINANCE_MAX => hdr.max_luminance = f,
                        LUMINANCE_MIN => hdr.min_luminance = f,
                        _ => {}
                    }
                    Ok(())
                })?;
            }
            _ => {}
        }
        Ok(())
    })?;
    if has_hdr {
        v.hdr = Some(hdr);
    }
    Ok(())
}

/// The audio settings (at the rate that plays), and the rate as written.
fn audio(r: &mut Reader, ae: &Element) -> Result<(AudioParams, u32)> {
    let mut a = AudioParams {
        sample_rate: 8000,
        channels: 1,
        bits: 0,
    };
    let mut out_rate = 0.0;
    children(r, ae, |r, e| {
        match e.id {
            SAMPLING_FREQUENCY => a.sample_rate = ebml::float(r, e)? as u32,
            OUTPUT_SAMPLING_FREQUENCY => out_rate = ebml::float(r, e)?,
            CHANNELS => a.channels = ebml::uint(r, e)? as u16,
            BIT_DEPTH => a.bits = ebml::uint(r, e)? as u16,
            _ => {}
        }
        Ok(())
    })?;
    // HE-AAC (SBR) stores the core rate and the real one separately.
    let core = a.sample_rate;
    if out_rate > 0.0 {
        a.sample_rate = out_rate as u32;
    }
    Ok((a, core))
}

fn encodings(r: &mut Reader, ee: &Element, t: &mut Raw) -> Result<()> {
    children(r, ee, |r, e| {
        if e.id != CONTENT_ENCODING {
            return Ok(());
        }
        children(r, e, |r, e| {
            match e.id {
                CONTENT_COMPRESSION => {
                    let (mut algo, mut settings) = (0u64, Vec::new());
                    children(r, e, |r, e| {
                        match e.id {
                            CONTENT_COMP_ALGO => algo = ebml::uint(r, e)?,
                            CONTENT_COMP_SETTINGS => settings = ebml::bytes(r, e)?,
                            _ => {}
                        }
                        Ok(())
                    })?;
                    match algo {
                        0 => t.zlib = true,
                        3 => t.strip = Some(settings),
                        // bzlib and lzo1x: deprecated and never seen in real files.
                        _ => t.encrypted = true,
                    }
                }
                CONTENT_ENCRYPTION => t.encrypted = true,
                _ => {}
            }
            Ok(())
        })
    })
}

pub fn codec_for(id: &str, private: &[u8], audio: Option<&AudioParams>) -> Codec {
    let pcm = |big_endian, float| Codec::Pcm {
        bits: audio.map_or(16, |a| a.bits as u8),
        big_endian,
        float,
        signed: false,
    };
    match id {
        "V_MPEG4/ISO/AVC" => Codec::H264,
        "V_MPEGH/ISO/HEVC" => Codec::Hevc,
        "V_AV1" => Codec::Av1,
        "V_VP9" => Codec::Vp9,
        "V_MPEG2" | "V_MPEG1" => Codec::Mpeg2,
        "A_AC3" | "A_AC3/BSID9" | "A_AC3/BSID10" => Codec::Ac3,
        "A_EAC3" => Codec::Eac3,
        "A_TRUEHD" | "A_MLP" => Codec::TrueHd,
        "A_FLAC" => Codec::Flac,
        "A_OPUS" => Codec::Opus,
        "A_VORBIS" => Codec::Vorbis,
        "A_MPEG/L3" | "A_MPEG/L2" => Codec::Mp3,
        "A_PCM/INT/LIT" => pcm(false, false),
        "A_PCM/INT/BIG" => pcm(true, false),
        "A_PCM/FLOAT/IEEE" => pcm(false, true),
        "S_TEXT/UTF8" | "S_TEXT/ASCII" => Codec::Srt,
        "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => Codec::Ass,
        "S_TEXT/WEBVTT" => Codec::WebVtt,
        "S_HDMV/PGS" => Codec::Pgs,
        "S_VOBSUB" => Codec::VobSub,
        s if s.starts_with("A_AAC") => Codec::Aac,
        s if s.starts_with("A_DTS") => Codec::Dts,
        "V_MS/VFW/FOURCC" if private.len() >= 20 => match &private[16..20] {
            b"H264" | b"h264" | b"AVC1" | b"avc1" => Codec::H264,
            b"HEVC" | b"hevc" | b"HVC1" | b"hvc1" => Codec::Hevc,
            f => Codec::Other(format!("VFW {}", String::from_utf8_lossy(f))),
        },
        s => Codec::Other(s.to_string()),
    }
}

fn build(mut t: Raw, id: TrackId) -> Option<(Track, Extra)> {
    let kind = match t.kind {
        1 => Kind::Video,
        2 => Kind::Audio,
        17 => Kind::Subtitle,
        _ => return None,
    };
    if !t.enabled || t.number == 0 {
        return None;
    }
    let codec = codec_for(&t.codec_id, &t.private, t.audio.as_ref());
    if codec == Codec::Aac && t.private.is_empty() {
        // Old files name the AAC kind in the codec id instead ("A_AAC/MPEG4/LC/SBR").
        if let Some(a) = t.audio.as_mut() {
            let id = &t.codec_id;
            let object = [("/MAIN", 1), ("/SSR", 3), ("/LTP", 4)]
                .iter()
                .find(|(k, _)| id.contains(k))
                .map_or(2, |&(_, o)| o);
            if id.ends_with("/SBR") && a.sample_rate == t.core_rate {
                a.sample_rate = t.core_rate.saturating_mul(2);
            }
            t.private = aac_config(object, t.core_rate, a.sample_rate, a.channels);
        }
    }
    let mut video = t.video;
    if let Some(v) = video.as_mut() {
        v.dovi = t.dovi;
        if t.default_duration_ns > 0 {
            v.fps = Some(1e9 / t.default_duration_ns as f64);
        }
        headers::fill_in(v, &codec, &t.private);
    }
    let language = if !t.language_bcp47.is_empty() {
        t.language_bcp47
    } else {
        t.language
    };
    let mut track = Track {
        id,
        kind,
        codec,
        codec_id: t.codec_id,
        private: Arc::from(t.private),
        language: normalise_language(&language),
        name: t.name,
        default: t.default,
        forced: t.forced,
        hearing_impaired: t.hearing_impaired,
        commentary: t.commentary,
        video,
        audio: t.audio,
    };
    track.read_name();
    let extra = Extra {
        number: t.number,
        strip: t.strip,
        zlib: t.zlib,
        default_duration: (t.default_duration_ns > 0)
            .then_some(Us((t.default_duration_ns / 1000) as i64)),
        encrypted: t.encrypted,
    };
    Some((track, extra))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::headers::tests::{hdr10_hvcc, BT709_FULL, HDR10};

    fn aac(id: &str, core: u32, out: u32) -> Track {
        let t = Raw {
            number: 1,
            kind: 2,
            enabled: true,
            codec_id: id.into(),
            audio: Some(AudioParams {
                sample_rate: out,
                channels: 2,
                bits: 0,
            }),
            core_rate: core,
            ..Default::default()
        };
        build(t, 0).unwrap().0
    }

    #[test]
    fn he_aac_without_codec_private_gets_its_real_setup() {
        // The real rate stated apart from the core's.
        let t = aac("A_AAC", 24_000, 48_000);
        assert_eq!(
            (&t.private[..], t.audio.unwrap().sample_rate),
            (&[0x2B, 0x11, 0x88, 0][..], 48_000)
        );
        // Only the codec id says SBR: the real rate is twice the core's.
        let t = aac("A_AAC/MPEG4/LC/SBR", 24_000, 24_000);
        assert_eq!(
            (&t.private[..], t.audio.unwrap().sample_rate),
            (&[0x2B, 0x11, 0x88, 0][..], 48_000)
        );
        // Plain LC.
        assert_eq!(
            &aac("A_AAC/MPEG4/LC", 48_000, 48_000).private[..],
            &[0x11, 0x90]
        );
    }

    #[test]
    fn what_the_file_leaves_out_about_the_picture_comes_from_its_setup_bytes() {
        let film = |color| {
            let raw = Raw {
                number: 1,
                kind: 1,
                enabled: true,
                codec_id: "V_MPEGH/ISO/HEVC".into(),
                private: hdr10_hvcc(),
                video: Some(VideoParams {
                    color,
                    ..Default::default()
                }),
                ..Default::default()
            };
            build(raw, 0).unwrap().0.video.unwrap()
        };
        let v = film(Color::default());
        assert_eq!((v.color, v.hdr.unwrap().max_cll), (HDR10, 1000));
        assert_eq!(film(BT709_FULL).color, BT709_FULL);
    }

    #[test]
    fn pixel_crop_sets_display_aspect_only_when_display_size_absent() {
        let ebml_u16 = |out: &mut Vec<u8>, id: u32, val: u16| {
            if id > 0xFF {
                out.extend_from_slice(&(id as u16).to_be_bytes());
            } else {
                out.push(id as u8);
            }
            out.push(0x82); // size = 2
            out.extend_from_slice(&val.to_be_bytes());
        };

        // 3840x2160 with top/bottom crop of 276 each -> effective display 3840x1608, coded dims kept.
        let mut body = Vec::new();
        ebml_u16(&mut body, PIXEL_WIDTH, 3840);
        ebml_u16(&mut body, PIXEL_HEIGHT, 2160);
        ebml_u16(&mut body, PIXEL_CROP_TOP, 276);
        ebml_u16(&mut body, PIXEL_CROP_BOTTOM, 276);
        let len = body.len() as u64;
        let mut r = Reader::new(Arc::new(body));
        let ve = Element {
            id: VIDEO,
            data: 0,
            size: Some(len),
        };
        let v = video(&mut r, &ve).unwrap();
        assert_eq!((v.width, v.height), (3840, 2160));
        assert_eq!(v.display, Some((3840, 1608)));

        // Explicit DisplayWidth/DisplayHeight wins over PixelCrop.
        let mut body = Vec::new();
        ebml_u16(&mut body, PIXEL_WIDTH, 3840);
        ebml_u16(&mut body, PIXEL_HEIGHT, 2160);
        ebml_u16(&mut body, PIXEL_CROP_TOP, 276);
        ebml_u16(&mut body, DISPLAY_WIDTH, 3840);
        ebml_u16(&mut body, DISPLAY_HEIGHT, 1600);
        let len = body.len() as u64;
        let mut r = Reader::new(Arc::new(body));
        let ve = Element {
            id: VIDEO,
            data: 0,
            size: Some(len),
        };
        let v = video(&mut r, &ve).unwrap();
        assert_eq!(v.display, Some((3840, 1600)));
    }
}
