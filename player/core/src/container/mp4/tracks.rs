//! One trak box → one player `Track`: what it is (handler, sample entry), its setup bytes in
//! the form the decoders expect (the same as Matroska's CodecPrivate), and how its clock maps
//! onto the film's (timescale, edit list).

use super::boxes::{children, Bx, Cur};
use crate::error::{Error, Result};
use crate::media::{
    normalise_language, AudioParams, Codec, Color, Dovi, HdrStatic, Kind, Track, VideoParams,
};
use std::sync::Arc;

/// How a track's samples need reshaping before they are packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    AsIs,
    /// 3GPP timed text: a 16-bit length, the UTF-8 text, then style boxes we don't use.
    TimedText,
}

pub struct TrackDef {
    /// The file's track_ID (tkhd), which fragments refer to.
    pub file_id: u32,
    pub track: Track,
    pub timescale: u32,
    /// Added to every presentation time, in the track's timescale (from the edit list).
    pub shift: i64,
    pub shape: Shape,
}

/// None for tracks the player has no use for (hint, metadata, chapters).
pub fn parse(trak: Bx, movie_timescale: u32) -> Result<Option<TrackDef>> {
    let tkhd = trak
        .child(b"tkhd")
        .ok_or_else(|| Error::malformed("mp4 trak without tkhd"))?;
    let (v, flags, mut c) = tkhd.full()?;
    c.uv(v)?;
    c.uv(v)?;
    let file_id = c.u32()?;
    let mdia = trak
        .child(b"mdia")
        .ok_or_else(|| Error::malformed("mp4 trak without mdia"))?;
    let (timescale, language) = mdhd(
        mdia.child(b"mdhd")
            .ok_or_else(|| Error::malformed("mp4 without mdhd"))?,
    )?;
    if timescale == 0 {
        return Err(Error::malformed("mp4 timescale 0"));
    }
    let handler = mdia
        .child(b"hdlr")
        .and_then(|h| h.body.get(8..12))
        .unwrap_or(b"    ");
    let kind = match handler {
        b"vide" => Kind::Video,
        b"soun" => Kind::Audio,
        b"sbtl" | b"subt" | b"text" => Kind::Subtitle,
        _ => return Ok(None),
    };
    let Some(entry) = mdia
        .path(&[b"minf", b"stbl", b"stsd"])
        .and_then(|s| children(s.body.get(8..)?).next())
    else {
        return Ok(None);
    };
    let name = trak
        .path(&[b"udta", b"name"])
        .map(|b| {
            String::from_utf8_lossy(b.body)
                .trim_matches(char::from(0))
                .trim()
                .to_string()
        })
        .unwrap_or_default();

    let mut track = Track {
        id: 0,
        kind,
        codec: Codec::Other(String::from_utf8_lossy(&entry.kind).into_owned()),
        codec_id: String::from_utf8_lossy(&entry.kind).into_owned(),
        private: Arc::from(&[][..]),
        language: normalise_language(&language),
        name: name.clone(),
        // tkhd "enabled"; the first audio and video tracks are the defaults (see mod.rs).
        default: false,
        forced: name.to_lowercase().contains("forced"),
        hearing_impaired: {
            let n = name.to_lowercase();
            n.contains("sdh") || n.contains("hearing")
        },
        commentary: name.to_lowercase().contains("comment"),
        video: None,
        audio: None,
    };
    let _enabled = flags & 1 != 0;
    let mut shape = Shape::AsIs;
    match kind {
        Kind::Video => video(entry, &mut track)?,
        Kind::Audio => audio(entry, &mut track)?,
        Kind::Subtitle => {
            if entry.is(b"tx3g") {
                track.codec = Codec::Srt;
                shape = Shape::TimedText;
            }
        }
    }
    let shift = edits(trak, movie_timescale, timescale);
    Ok(Some(TrackDef {
        file_id,
        track,
        timescale,
        shift,
        shape,
    }))
}

fn mdhd(b: Bx) -> Result<(u32, String)> {
    let (v, _, mut c) = b.full()?;
    c.uv(v)?;
    c.uv(v)?;
    let ts = c.u32()?;
    c.uv(v)?;
    let l = c.u16()?;
    let lang: String = [(l >> 10) & 0x1F, (l >> 5) & 0x1F, l & 0x1F]
        .iter()
        .filter(|&&x| x > 0)
        .map(|&x| (x as u8 + 0x60) as char)
        .collect();
    Ok((ts, lang))
}

/// The edit list's effect, in track ticks: an empty first edit delays the track, and the first
/// real edit's media time is where it starts (often skipping encoder delay or B-frame lead-in).
fn edits(trak: Bx, movie_ts: u32, track_ts: u32) -> i64 {
    let Some(elst) = trak.path(&[b"edts", b"elst"]) else {
        return 0;
    };
    let Ok((v, _, mut c)) = elst.full() else {
        return 0;
    };
    let Ok(n) = c.u32() else { return 0 };
    let mut delay = 0i64;
    for _ in 0..n {
        let (Ok(dur), Ok(media)) = (c.uv(v), c.uv(v)) else {
            return 0;
        };
        let media = if v == 1 {
            media as i64
        } else {
            media as u32 as i32 as i64
        };
        if c.u32().is_err() {
            return 0;
        }
        if media == -1 {
            if movie_ts > 0 {
                let d = dur as i128 * track_ts as i128 / movie_ts as i128;
                delay = delay.saturating_add(d.clamp(0, i64::MAX as i128) as i64);
            }
            continue;
        }
        return delay.saturating_sub(media);
    }
    delay
}

/// Visual sample entry: 78 bytes of fixed fields, then boxes.
fn video(e: Bx, t: &mut Track) -> Result<()> {
    let mut c = Cur::new(e.body);
    c.skip(24)?;
    let width = c.u16()? as u32;
    let height = c.u16()? as u32;
    let rest = e.body.get(78..).unwrap_or(&[]);
    let mut v = VideoParams {
        width,
        height,
        ..Default::default()
    };
    let mut dovi = None;
    for b in children(rest) {
        match &b.kind {
            b"avcC" | b"hvcC" | b"av1C" | b"vpcC" => t.private = Arc::from(b.body),
            b"dvcC" | b"dvvC" | b"dvwC" => dovi = Dovi::parse(b.body),
            b"colr" if b.body.get(..4) == Some(b"nclx") => {
                let mut c = Cur::new(&b.body[4..]);
                v.color = Color {
                    primaries: c.u16().unwrap_or(0) as u8,
                    transfer: c.u16().unwrap_or(0) as u8,
                    matrix: c.u16().unwrap_or(0) as u8,
                    range: match c.u8() {
                        Ok(x) if x & 0x80 != 0 => 2,
                        Ok(_) => 1,
                        Err(_) => 0,
                    },
                };
            }
            b"mdcv" => {
                let mut c = Cur::new(b.body);
                let mut h = v.hdr.unwrap_or_default();
                // Display primaries in G, B, R order, in 0.00002 units; luminance in 0.0001 cd/m².
                let mut xy = || -> Result<(f32, f32)> {
                    Ok((c.u16()? as f32 * 0.00002, c.u16()? as f32 * 0.00002))
                };
                if let (Ok(g), Ok(bl), Ok(r), Ok(w)) = (xy(), xy(), xy(), xy()) {
                    h.primaries = [r, g, bl];
                    h.white = w;
                    if let (Ok(max), Ok(min)) = (c.u32(), c.u32()) {
                        h.max_luminance = max as f32 * 0.0001;
                        h.min_luminance = min as f32 * 0.0001;
                    }
                    v.hdr = Some(h);
                }
            }
            b"clli" => {
                let mut c = Cur::new(b.body);
                let mut h: HdrStatic = v.hdr.unwrap_or_default();
                h.max_cll = c.u16().unwrap_or(0);
                h.max_fall = c.u16().unwrap_or(0);
                v.hdr = Some(h);
            }
            b"pasp" => {
                let mut c = Cur::new(b.body);
                if let (Ok(h), Ok(vs)) = (c.u32(), c.u32()) {
                    if h > 0 && vs > 0 && h != vs {
                        let w = (width as u64 * h as u64 / vs as u64).min(u32::MAX as u64);
                        v.display = Some((w as u32, height));
                    }
                }
            }
            _ => {}
        }
    }
    t.codec = match &e.kind {
        b"avc1" | b"avc3" => Codec::H264,
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => Codec::Hevc,
        b"av01" => Codec::Av1,
        b"vp09" => Codec::Vp9,
        k => Codec::Other(String::from_utf8_lossy(k).into_owned()),
    };
    // A vp09 track's vpcC isn't what MediaCodec takes; it needs no setup bytes at all.
    if t.codec == Codec::Vp9 {
        t.private = Arc::from(&[][..]);
    }
    if !t.private.is_empty() {
        match t.codec {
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
    v.dovi = dovi;
    t.video = Some(v);
    Ok(())
}

/// Audio sample entry: 28 bytes of fixed fields (QuickTime versions 1 and 2 add more), then boxes.
fn audio(e: Bx, t: &mut Track) -> Result<()> {
    let mut c = Cur::new(e.body);
    c.skip(8)?;
    let qt_version = c.u16()?;
    c.skip(6)?;
    let mut channels = c.u16()?;
    let mut bits = c.u16()?;
    c.skip(4)?;
    let mut rate = c.u32()? >> 16;
    // QuickTime's lpcm says its shape in flags: float, big-endian, signed.
    let mut lpcm = (false, false, true);
    let fixed = match qt_version {
        1 => 28 + 16,
        2 => {
            // Version 2 keeps the real values here.
            c.skip(4)?;
            rate = f64::from_bits(c.u64()?) as u32;
            channels = c.u32()? as u16;
            c.skip(4)?;
            bits = c.u32()? as u16;
            let flags = c.u32()?;
            lpcm = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
            28 + 36
        }
        _ => 28,
    };
    let rest = e.body.get(fixed..).unwrap_or(&[]);
    let kids: Vec<Bx> = children(rest).collect();
    let find = |k: &[u8; 4]| kids.iter().find(|b| b.is(k)).copied();
    // QuickTime's in24, in32, fl32 and fl64 are big-endian unless an enda box (on its own,
    // or in wave) says little.
    let big = find(b"enda")
        .or_else(|| find(b"wave").and_then(|w| w.child(b"enda")))
        .is_none_or(|b| b.body.get(1) != Some(&1));
    t.codec = match &e.kind {
        b"mp4a" => match find(b"esds").and_then(|b| esds(b.body)) {
            Some((oti, asc)) => {
                t.private = Arc::from(asc);
                match oti {
                    0x40 | 0x66 | 0x67 | 0x68 => Codec::Aac,
                    0x69 | 0x6B => Codec::Mp3,
                    0xA5 => Codec::Ac3,
                    0xA6 => Codec::Eac3,
                    0xA9 => Codec::Dts,
                    _ => Codec::Other(format!("mp4a/{oti:02x}")),
                }
            }
            None => Codec::Aac,
        },
        b"ac-3" => {
            if let Some(n) = find(b"dac3").and_then(|b| ac3_channels(b.body, false)) {
                channels = n;
            }
            Codec::Ac3
        }
        b"ec-3" => {
            if let Some(n) = find(b"dec3").and_then(|b| ac3_channels(b.body, true)) {
                channels = n;
            }
            Codec::Eac3
        }
        b"Opus" => {
            if let Some(b) = find(b"dOps") {
                t.private = Arc::from(opus_head(b.body));
            }
            Codec::Opus
        }
        b"fLaC" => {
            if let Some(b) = find(b"dfLa") {
                // dfLa is a full box around the FLAC metadata blocks; decoders want "fLaC" + blocks.
                let mut p = b"fLaC".to_vec();
                p.extend_from_slice(b.body.get(4..).unwrap_or(&[]));
                t.private = Arc::from(p);
            }
            Codec::Flac
        }
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" | b"dtsx" => Codec::Dts,
        b"mlpa" => Codec::TrueHd,
        b".mp3" => Codec::Mp3,
        b"sowt" => Codec::Pcm {
            bits: bits as u8,
            big_endian: false,
            float: false,
            signed: true,
        },
        b"twos" => Codec::Pcm {
            bits: bits as u8,
            big_endian: true,
            float: false,
            signed: true,
        },
        b"lpcm" => Codec::Pcm {
            bits: bits as u8,
            big_endian: lpcm.1,
            float: lpcm.0,
            signed: lpcm.2,
        },
        b"raw " => Codec::Pcm {
            bits: 8,
            big_endian: false,
            float: false,
            signed: false,
        },
        b"fl32" | b"fl64" => Codec::Pcm {
            bits: if &e.kind == b"fl64" { 64 } else { 32 },
            big_endian: big,
            float: true,
            signed: true,
        },
        b"in24" | b"in32" => Codec::Pcm {
            bits: if &e.kind == b"in24" { 24 } else { 32 },
            big_endian: big,
            float: false,
            signed: true,
        },
        k => Codec::Other(String::from_utf8_lossy(k).into_owned()),
    };
    t.audio = Some(AudioParams {
        sample_rate: rate,
        channels,
        bits,
    });
    Ok(())
}

/// (object type, decoder specific info) from an esds box's descriptors.
fn esds(b: &[u8]) -> Option<(u8, Vec<u8>)> {
    let mut c = Cur::new(b.get(4..)?);
    let mut oti = 0u8;
    loop {
        let tag = c.u8().ok()?;
        // Sizes are 1-4 bytes of 7 bits each.
        let mut len = 0usize;
        for _ in 0..4 {
            let x = c.u8().ok()?;
            len = (len << 7) | (x & 0x7F) as usize;
            if x & 0x80 == 0 {
                break;
            }
        }
        match tag {
            0x03 => {
                c.skip(2).ok()?;
                let f = c.u8().ok()?;
                if f & 0x80 != 0 {
                    c.skip(2).ok()?;
                }
                if f & 0x40 != 0 {
                    let n = c.u8().ok()? as usize;
                    c.skip(n).ok()?;
                }
                if f & 0x20 != 0 {
                    c.skip(2).ok()?;
                }
            }
            0x04 => {
                oti = c.u8().ok()?;
                c.skip(12).ok()?;
            }
            0x05 => return Some((oti, c.bytes(len).ok()?.to_vec())),
            _ => {
                if oti != 0 {
                    return Some((oti, Vec::new()));
                }
                c.skip(len).ok()?;
            }
        }
        if c.left() == 0 {
            return (oti != 0).then(|| (oti, Vec::new()));
        }
    }
}

/// Channels from dac3 (AC-3) or the first substream of dec3 (E-AC-3).
fn ac3_channels(b: &[u8], eac3: bool) -> Option<u16> {
    // dac3: fscod(2) bsid(5) bsmod(3) acmod(3) lfeon(1) …
    // dec3: data_rate(13) num_ind_sub(3), then fscod(2) bsid(5) reserved(1) asvc(1) bsmod(3) acmod(3) lfeon(1) …
    let bits = if eac3 {
        let w = u32::from_be_bytes([*b.first()?, *b.get(1)?, *b.get(2)?, *b.get(3)?]);
        w & 0x0F // acmod(3) lfeon(1): the low bits of byte 3
    } else {
        let w = u32::from_be_bytes([0, *b.first()?, *b.get(1)?, *b.get(2)?]);
        (w >> 10) & 0x0F
    };
    let acmod = (bits >> 1) as usize;
    let lfe = (bits & 1) as u16;
    Some([2u16, 1, 2, 3, 3, 4, 4, 5][acmod] + lfe)
}

/// dOps (Opus in MP4, big-endian) → OpusHead (as in Ogg and Matroska, little-endian).
fn opus_head(d: &[u8]) -> Vec<u8> {
    let mut c = Cur::new(d);
    let mut h = b"OpusHead".to_vec();
    let (Ok(_v), Ok(ch), Ok(pre), Ok(rate), Ok(gain), Ok(family)) =
        (c.u8(), c.u8(), c.u16(), c.u32(), c.u16(), c.u8())
    else {
        return h;
    };
    h.push(1);
    h.push(ch);
    h.extend_from_slice(&pre.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&gain.to_le_bytes());
    h.push(family);
    h.extend_from_slice(c.rest());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esds_aac() {
        // full box header, ES_Descriptor(3) > DecoderConfig(4, oti 0x40) > DSI(5, 2 bytes).
        let b = [
            0, 0, 0, 0, 0x03, 0x19, 0, 1, 0, 0x04, 0x11, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0x05, 0x02, 0x11, 0x90,
        ];
        assert_eq!(esds(&b), Some((0x40, vec![0x11, 0x90])));
    }

    #[test]
    fn dac3_and_dec3_channels() {
        // AC-3 5.1: fscod 0, bsid 8, bsmod 0, acmod 7, lfe 1 → 00 01000 000 111 1 00000 00000.
        let dac3 = [0x10, 0x3C, 0x00];
        assert_eq!(ac3_channels(&dac3, false), Some(6));
        // E-AC-3 5.1: data_rate/num_ind_sub, then fscod 0 bsid 16 r0 asvc0 bsmod0 acmod 7 lfe 1.
        let dec3 = [0x02, 0x00, 0b0010_0000, 0b0000_1111, 0];
        assert_eq!(ac3_channels(&dec3, true), Some(6));
    }

    #[test]
    fn opus_head_from_dops() {
        let d = [0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0];
        let h = opus_head(&d);
        assert_eq!(&h[..8], b"OpusHead");
        assert_eq!(h[9], 2);
        assert_eq!(u16::from_le_bytes([h[10], h[11]]), 312);
        assert_eq!(u32::from_le_bytes([h[12], h[13], h[14], h[15]]), 48_000);
    }

    #[test]
    fn hevc_video_entry_falls_back_to_hvcc_color_and_hdr() {
        let mk_box = |kind: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        };
        // Minimal HEVC SPS with BT.2020 + PQ + limited range.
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
        push(&mut bits, 0, 4);
        push(&mut bits, 0, 3);
        push(&mut bits, 1, 1);
        bits.extend(std::iter::repeat_n(0u8, 96));
        push_ue(&mut bits, 0);
        push_ue(&mut bits, 1);
        push_ue(&mut bits, 3840);
        push_ue(&mut bits, 2160);
        bits.push(0);
        push_ue(&mut bits, 2);
        push_ue(&mut bits, 2);
        push_ue(&mut bits, 4);
        bits.push(0);
        for _ in 0..9 {
            push_ue(&mut bits, 0);
        }
        bits.extend([0, 0, 0, 0]);
        push_ue(&mut bits, 0);
        bits.extend([0, 0, 0, 1, 0, 0, 1]); // lt=0, mvp=0, smooth=0, vui=1, ar=0, os=0, vst=1
        push(&mut bits, 5, 3);
        bits.extend([0, 1]); // full=0 (limited), colour_desc=1
        push(&mut bits, 9, 8);
        push(&mut bits, 16, 8);
        push(&mut bits, 9, 8);
        bits.push(1);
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
        let sei = vec![39 << 1, 1, 144, 4, 0x03, 0xE8, 0x01, 0x90, 0x80];
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[1] = 2;
        hvcc[17] = 0xFA;
        hvcc[21] = 0x0F;
        hvcc[22] = 2;
        for (k, n) in [(33u8, sps), (39u8, sei)] {
            hvcc.push(0x80 | k);
            hvcc.extend_from_slice(&1u16.to_be_bytes());
            hvcc.extend_from_slice(&(n.len() as u16).to_be_bytes());
            hvcc.extend_from_slice(&n);
        }

        // Visual sample entry: 78 fixed bytes + hvcC box (no colr/clli).
        let mut entry = vec![0u8; 78];
        entry[24..26].copy_from_slice(&3840u16.to_be_bytes());
        entry[26..28].copy_from_slice(&2160u16.to_be_bytes());
        entry.extend_from_slice(&mk_box(b"hvcC", &hvcc));

        let mut track = Track {
            id: 0,
            kind: Kind::Video,
            codec: Codec::Other(String::new()),
            codec_id: "hvc1".into(),
            private: Arc::from(&[][..]),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: None,
        };
        video(
            Bx {
                kind: *b"hvc1",
                body: &entry,
            },
            &mut track,
        )
        .unwrap();
        let v = track.video.unwrap();
        assert_eq!(
            v.color,
            Color {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                range: 1,
            }
        );
        assert_eq!(v.hdr.map(|h| (h.max_cll, h.max_fall)), Some((1000, 400)));

        // Explicit colr box wins over hvcC.
        let mut colr = b"nclx".to_vec();
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.push(0x80); // full range
        entry.extend_from_slice(&mk_box(b"colr", &colr));
        let mut track2 = Track {
            id: 0,
            kind: Kind::Video,
            codec: Codec::Other(String::new()),
            codec_id: "hvc1".into(),
            private: Arc::from(&[][..]),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: None,
        };
        video(
            Bx {
                kind: *b"hvc1",
                body: &entry,
            },
            &mut track2,
        )
        .unwrap();
        assert_eq!(
            track2.video.unwrap().color,
            Color {
                primaries: 1,
                transfer: 1,
                matrix: 1,
                range: 2,
            }
        );
    }
}
