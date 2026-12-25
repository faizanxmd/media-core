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
    let (mut dw, mut dh, mut unit) = (None, None, 0u64);
    let (mut crop_top, mut crop_bottom, mut crop_left, mut crop_right) = (0u64, 0u64, 0u64, 0u64);
    children(r, ve, |r, e| {
        match e.id {
            PIXEL_WIDTH => v.width = ebml::uint(r, e)? as u32,
            PIXEL_HEIGHT => v.height = ebml::uint(r, e)? as u32,
            PIXEL_CROP_BOTTOM => crop_bottom = ebml::uint(r, e)?,
            PIXEL_CROP_TOP => crop_top = ebml::uint(r, e)?,
            PIXEL_CROP_LEFT => crop_left = ebml::uint(r, e)?,
            PIXEL_CROP_RIGHT => crop_right = ebml::uint(r, e)?,
            DISPLAY_WIDTH => dw = Some(ebml::uint(r, e)?),
            DISPLAY_HEIGHT => dh = Some(ebml::uint(r, e)?),
            DISPLAY_UNIT => unit = ebml::uint(r, e)?,
            COLOUR => colour(r, e, &mut v)?,
            _ => {}
        }
        Ok(())
    })?;
    let cropped = (
        (v.width as u64).saturating_sub(crop_left.saturating_add(crop_right)),
        (v.height as u64).saturating_sub(crop_top.saturating_add(crop_bottom)),
    );
    v.display = display(&v, cropped, (dw, dh), unit);
    Ok(v)
}

/// How the whole coded frame is to be shown, when its pixels aren't square.
///
/// DisplayWidth and DisplayHeight are of the picture left after PixelCrop, and nobody here
/// cuts that off, so they only say what shape its pixels have. In pixels (unit 0) a missing
/// one is the cropped size; in centimetres, inches (1, 2) or as a bare ratio (3) both must be
/// there. Unit 4 is "unknown".
fn display(
    v: &VideoParams,
    (cw, ch): (u64, u64),
    (dw, dh): (Option<u64>, Option<u64>),
    unit: u64,
) -> Option<(u32, u32)> {
    let (dw, dh) = match unit {
        0 => (dw.unwrap_or(cw), dh.unwrap_or(ch)),
        1..=3 => (dw?, dh?),
        _ => return None,
    };
    if [cw, ch, dw, dh].contains(&0) {
        return None;
    }
    let pixel = (dw as f64 / dh as f64) / (cw as f64 / ch as f64);
    if !PIXEL_ASPECTS.contains(&pixel) {
        return None;
    }
    let width = (v.width as f64 * pixel).round() as u32;
    (width != v.width).then_some((width, v.height))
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

    /// The picture settings of a track with these elements.
    fn picture(elements: &[(u32, u64)]) -> VideoParams {
        let mut body = Vec::new();
        for &(id, val) in elements {
            let id = id.to_be_bytes();
            body.extend_from_slice(&id[id.iter().position(|&b| b != 0).unwrap()..]);
            body.push(0x88); // eight bytes follow
            body.extend_from_slice(&val.to_be_bytes());
        }
        let size = Some(body.len() as u64);
        let ve = Element {
            id: VIDEO,
            data: 0,
            size,
        };
        video(&mut Reader::new(Arc::new(body)), &ve).unwrap()
    }

    fn sized(w: u64, h: u64, more: &[(u32, u64)]) -> VideoParams {
        picture(&[&[(PIXEL_WIDTH, w), (PIXEL_HEIGHT, h)], more].concat())
    }

    #[test]
    fn display_size_says_the_shape_of_the_pixels_in_any_unit() {
        let shown = |w, h, dw, dh, unit| {
            let size = [
                (DISPLAY_WIDTH, dw),
                (DISPLAY_HEIGHT, dh),
                (DISPLAY_UNIT, unit),
            ];
            sized(w, h, &size).display
        };
        // A wide DVD in pixels, as a ratio, and in centimetres.
        assert_eq!(shown(720, 576, 1024, 576, 0), Some((1024, 576)));
        assert_eq!(shown(720, 576, 16, 9, 3), Some((1024, 576)));
        assert_eq!(shown(720, 576, 32, 18, 1), Some((1024, 576)));
        // Only the height differs: the same shape at the coded height.
        assert_eq!(shown(720, 480, 720, 540, 0), Some((640, 480)));
        // Square pixels, however they are written.
        assert_eq!(shown(1920, 1080, 1920, 1080, 0), None);
        assert_eq!(shown(1920, 1080, 1280, 720, 0), None);
        assert_eq!(shown(1920, 1080, 16, 9, 3), None);
        assert_eq!(shown(3840, 1608, 3840, 1608, 3), None);
        // The unit comes first in some files.
        let first = [(DISPLAY_UNIT, 3), (DISPLAY_WIDTH, 4), (DISPLAY_HEIGHT, 3)];
        assert_eq!(sized(720, 576, &first).display, Some((768, 576)));
    }

    #[test]
    fn a_display_size_that_makes_no_sense_is_left_out() {
        for (dw, dh, unit) in [
            (0, 9, 3),
            (16, 0, 3),
            (0, 0, 0),
            (16, 9, 4),
            (16, 9, 77),
            (1, u64::MAX, 3),
            (u64::MAX, 1, 0),
            // 2^32 once became 0.
            (1 << 32, 1, 0),
            (1920, 1, 0),
        ] {
            let size = [
                (DISPLAY_WIDTH, dw),
                (DISPLAY_HEIGHT, dh),
                (DISPLAY_UNIT, unit),
            ];
            let v = sized(720, 576, &size);
            assert_eq!((v.display, v.pixel_aspect()), (None, 1.0), "{size:?}");
        }
        // One of the two missing: the coded size in pixels, nothing as a ratio.
        let wide = [(DISPLAY_WIDTH, 1024)];
        assert_eq!(sized(720, 576, &wide).display, Some((1024, 576)));
        let half = [(DISPLAY_WIDTH, 16), (DISPLAY_UNIT, 3)];
        assert_eq!(sized(720, 576, &half).display, None);
        // No frame size at all.
        let none = picture(&[(DISPLAY_WIDTH, 16), (DISPLAY_HEIGHT, 9), (DISPLAY_UNIT, 3)]);
        assert_eq!(none.display, None);
    }

    /// The player shows the whole frame, bars and all: a crop must not stretch it.
    #[test]
    fn a_crop_never_changes_the_shape_of_the_pixels() {
        let crop = [(PIXEL_CROP_TOP, 276), (PIXEL_CROP_BOTTOM, 276)];
        let with = |more: &[(u32, u64)]| sized(3840, 2160, &[&crop, more].concat());
        let v = with(&[]);
        assert_eq!((v.width, v.height, v.display), (3840, 2160, None));
        // The size after cropping, in pixels and as a ratio (160:67).
        let pixels = [(DISPLAY_WIDTH, 3840), (DISPLAY_HEIGHT, 1608)];
        assert_eq!(with(&pixels).display, None);
        let ratio = [
            (DISPLAY_WIDTH, 160),
            (DISPLAY_HEIGHT, 67),
            (DISPLAY_UNIT, 3),
        ];
        assert_eq!(with(&ratio).display, None);
        // Non-square pixels stay so beside a crop.
        let dvd = [
            (PIXEL_CROP_LEFT, 8),
            (PIXEL_CROP_RIGHT, 8),
            (DISPLAY_WIDTH, 704 * 16),
            (DISPLAY_HEIGHT, 576 * 11),
        ];
        let v = sized(720, 576, &dvd);
        assert_eq!(v.display, Some((1047, 576)));
        assert!((v.pixel_aspect() - 16.0 / 11.0).abs() < 0.001);
        // A crop of everything says nothing.
        assert_eq!(sized(720, 576, &[(PIXEL_CROP_TOP, u64::MAX)]).display, None);
    }
}
