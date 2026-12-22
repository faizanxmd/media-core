//! Matroska `Tracks`: one `TrackEntry` per stream, turned into the player's `Track`.

use super::ebml::{self, children, Element};
use super::ids::*;
use crate::bytes::Reader;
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
    let bits = audio.map(|a| a.bits as u8).unwrap_or(16);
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
        "A_PCM/INT/LIT" => Codec::Pcm {
            bits,
            big_endian: false,
            float: false,
            signed: false,
        },
        "A_PCM/INT/BIG" => Codec::Pcm {
            bits,
            big_endian: true,
            float: false,
            signed: false,
        },
        "A_PCM/FLOAT/IEEE" => Codec::Pcm {
            bits,
            big_endian: false,
            float: true,
            signed: false,
        },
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
            t.private =
                crate::codec::audio::aac_config(object, t.core_rate, a.sample_rate, a.channels);
        }
    }
    let mut video = t.video;
    if let Some(v) = video.as_mut() {
        v.dovi = t.dovi;
        if t.default_duration_ns > 0 {
            v.fps = Some(1e9 / t.default_duration_ns as f64);
        }
        if !t.private.is_empty() {
            match codec {
                Codec::Hevc => {
                    let (color, hdr) = crate::codec::nal::hvcc_color_and_hdr(&t.private);
                    if let Some(c) = color {
                        crate::codec::nal::merge_color(&mut v.color, c);
                    }
                    crate::codec::nal::merge_hdr(&mut v.hdr, hdr);
                }
                Codec::H264 => {
                    if let Some(c) = crate::codec::nal::avcc_color(&t.private) {
                        crate::codec::nal::merge_color(&mut v.color, c);
                    }
                }
                _ => {}
            }
        }
    }
    let language = if !t.language_bcp47.is_empty() {
        t.language_bcp47
    } else {
        t.language
    };
    let commentary = t.commentary || t.name.to_lowercase().contains("comment");
    let hearing_impaired = t.hearing_impaired || {
        let n = t.name.to_lowercase();
        n.contains("sdh") || n.contains("hearing")
    };
    let forced = t.forced || t.name.to_lowercase().contains("forced");
    let track = Track {
        id,
        kind,
        codec,
        codec_id: t.codec_id,
        private: Arc::from(t.private),
        language: crate::media::normalise_language(&language),
        name: t.name,
        default: t.default,
        forced,
        hearing_impaired,
        commentary,
        video,
        audio: t.audio,
    };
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

    fn minimal_hevc_hvcc(color: Color, cll: Option<(u16, u16)>) -> Vec<u8> {
        // Minimal valid HEVC SPS with VUI colour description.
        let mut bits = Vec::<u8>::new();
        let push = |bits: &mut Vec<u8>, val: u32, n: u32| {
            for i in (0..n).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        };
        let push_ue = |bits: &mut Vec<u8>, v: u32| {
            let cn = v as u64 + 1;
            let len = 64 - cn.leading_zeros();
            for _ in 0..len - 1 {
                bits.push(0);
            }
            for i in (0..len).rev() {
                bits.push(((cn >> i) & 1) as u8);
            }
        };
        push(&mut bits, 0, 4); // vps_id
        push(&mut bits, 0, 3); // max_sub_layers_minus1 = 0
        push(&mut bits, 1, 1); // temporal_id_nesting
        bits.extend(std::iter::repeat_n(0u8, 96)); // general profile_tier_level
        push_ue(&mut bits, 0); // sps_id
        push_ue(&mut bits, 1); // chroma_format_idc = 4:2:0
        push_ue(&mut bits, 3840); // width
        push_ue(&mut bits, 2160); // height
        bits.push(0); // conformance_window_flag
        push_ue(&mut bits, 2); // bit_depth_luma_minus8
        push_ue(&mut bits, 2); // bit_depth_chroma_minus8
        push_ue(&mut bits, 4); // log2_max_poc_lsb_minus4
        bits.push(0); // sub_layer_ordering_info_present_flag
        for _ in 0..3 {
            push_ue(&mut bits, 0);
        }
        for _ in 0..6 {
            push_ue(&mut bits, 0);
        }
        bits.push(0); // scaling_list_enabled
        bits.push(0); // amp_enabled
        bits.push(0); // sao_enabled
        bits.push(0); // pcm_enabled
        push_ue(&mut bits, 0); // num_st_rps
        bits.push(0); // lt_ref_pics
        bits.push(0); // temporal_mvp
        bits.push(0); // strong_intra_smoothing
        bits.push(1); // vui_parameters_present_flag
        bits.push(0); // aspect_ratio_info_present_flag
        bits.push(0); // overscan_info_present_flag
        bits.push(1); // video_signal_type_present_flag
        push(&mut bits, 5, 3); // video_format
        bits.push(if color.range == 2 { 1 } else { 0 });
        bits.push(1); // colour_description_present_flag
        push(&mut bits, color.primaries as u32, 8);
        push(&mut bits, color.transfer as u32, 8);
        push(&mut bits, color.matrix as u32, 8);
        bits.push(1); // rbsp_stop_one_bit
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }
        let rbsp: Vec<u8> = bits
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | b))
            .collect();
        let mut sps = vec![33 << 1, 1];
        let mut zeros = 0u32;
        for b in rbsp {
            if zeros >= 2 && b <= 3 {
                sps.push(3);
                zeros = 0;
            }
            sps.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }

        let mut nals: Vec<(u8, Vec<u8>)> = vec![(33, sps)];
        if let Some((max_cll, max_fall)) = cll {
            let mut sei = vec![39 << 1, 1, 144, 4];
            sei.extend_from_slice(&max_cll.to_be_bytes());
            sei.extend_from_slice(&max_fall.to_be_bytes());
            sei.push(0x80);
            nals.push((39, sei));
        }

        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[1] = 2; // Main 10
        hvcc[12] = 153;
        hvcc[16] = 0xFD;
        hvcc[17] = 0xFA;
        hvcc[18] = 0xFA;
        hvcc[21] = 0x0F;
        hvcc[22] = nals.len() as u8;
        for (k, n) in nals {
            hvcc.push(0x80 | k);
            hvcc.extend_from_slice(&1u16.to_be_bytes());
            hvcc.extend_from_slice(&(n.len() as u16).to_be_bytes());
            hvcc.extend_from_slice(&n);
        }
        hvcc
    }

    #[test]
    fn hevc_bitstream_fills_missing_colour_and_container_wins_when_present() {
        let hdr10 = Color {
            primaries: 9,
            transfer: 16,
            matrix: 9,
            range: 1,
        };
        let hvcc = minimal_hevc_hvcc(hdr10, Some((1000, 400)));

        // Container omits Colour -> bitstream VUI and SEI fill in.
        let t = build(
            Raw {
                number: 1,
                kind: 1,
                enabled: true,
                codec_id: "V_MPEGH/ISO/HEVC".into(),
                private: hvcc.clone(),
                video: Some(VideoParams {
                    width: 3840,
                    height: 2160,
                    ..Default::default()
                }),
                ..Default::default()
            },
            0,
        )
        .unwrap()
        .0;
        let v = t.video.unwrap();
        assert_eq!(v.color, hdr10);
        assert_eq!(v.hdr.map(|h| (h.max_cll, h.max_fall)), Some((1000, 400)));

        // Container explicitly sets BT.709 -> container wins over bitstream.
        let bt709 = Color {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            range: 2,
        };
        let t = build(
            Raw {
                number: 1,
                kind: 1,
                enabled: true,
                codec_id: "V_MPEGH/ISO/HEVC".into(),
                private: hvcc.clone(),
                video: Some(VideoParams {
                    width: 3840,
                    height: 2160,
                    color: bt709,
                    hdr: Some(HdrStatic {
                        max_cll: 600,
                        max_fall: 250,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            0,
        )
        .unwrap()
        .0;
        let v = t.video.unwrap();
        assert_eq!(v.color, bt709);
        assert_eq!(v.hdr.map(|h| (h.max_cll, h.max_fall)), Some((600, 250)));

        // Container sets H.273 unspecified (2) -> bitstream fills concrete values.
        let t = build(
            Raw {
                number: 1,
                kind: 1,
                enabled: true,
                codec_id: "V_MPEGH/ISO/HEVC".into(),
                private: hvcc,
                video: Some(VideoParams {
                    width: 3840,
                    height: 2160,
                    color: Color {
                        primaries: 2,
                        transfer: 2,
                        matrix: 2,
                        range: 0,
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
            0,
        )
        .unwrap()
        .0;
        assert_eq!(t.video.unwrap().color, hdr10);
    }

    #[test]
    fn pixel_crop_sets_display_aspect_only_when_display_size_absent() {
        struct Mem(Vec<u8>);
        impl crate::bytes::ByteSource for Mem {
            fn len(&self) -> Option<u64> {
                Some(self.0.len() as u64)
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
                let s = (offset as usize).min(self.0.len());
                let n = buf.len().min(self.0.len() - s);
                buf[..n].copy_from_slice(&self.0[s..s + n]);
                Ok(n)
            }
        }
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
        let mut r = Reader::new(Arc::new(Mem(body)));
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
        let mut r = Reader::new(Arc::new(Mem(body)));
        let ve = Element {
            id: VIDEO,
            data: 0,
            size: Some(len),
        };
        let v = video(&mut r, &ve).unwrap();
        assert_eq!(v.display, Some((3840, 1600)));
    }
}
