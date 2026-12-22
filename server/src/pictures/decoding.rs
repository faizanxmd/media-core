//! One key picture of a film in, one small JPEG out.
//!
//! `shared` reads the key pictures' packets; ffmpeg only decodes them. A batch goes down one
//! pipe as a raw stream (H.264, HEVC, MPEG-2) or IVF (AV1, VP9), and JPEGs come back. For
//! that each key picture has to decode alone:
//! - H.264: length-prefixed NAL units become start codes, with the avcC's SPS/PPS before
//!   each picture. ffmpeg decodes with `low_delay` (pictures come out in the order they go
//!   in) and `showall` (an I picture that isn't an IDR is still shown).
//! - HEVC: the same with the hvcC's VPS/SPS/PPS, and each CRA (an open-GOP key picture) is
//!   re-labelled BLA_W_LP, which tells the decoder nothing before it exists: no reference
//!   errors, and it flushes what came before, so the order holds. RASL pictures (which need
//!   what came before) are dropped.
//! - AV1: a temporal unit in IVF, with a temporal delimiter and the av1C's sequence header
//!   when the packet lacks one. VP9: the packet in IVF.
//!
//! When a batch gives another number of JPEGs than went in, it is decoded again one picture
//! at a time, so a picture never lands on another one's time.

use crate::pictures::ffmpeg;
use shared::codec::nal;
use shared::media::{Codec, Track};
use std::time::Duration;

/// 320 px wide, as the apps show them.
const SCALE: &str = "scale=320:-2,format=yuvj420p";
const QUALITY: &str = "8";
/// One ffmpeg run taking longer than this is stopped and gives nothing.
const LIMIT: Duration = Duration::from_secs(120);

/// What came of a batch.
#[derive(Debug)]
pub struct Decoded {
    /// One for each picture that went in, in order: its JPEG, or None when it didn't decode.
    pub jpegs: Vec<Option<Vec<u8>>>,
    /// How often ffmpeg ran: once, unless the batch didn't add up.
    pub runs: usize,
}

/// How a track's key pictures are handed to ffmpeg.
#[derive(Debug)]
pub enum Decoder {
    /// Parameter sets (start codes) and the NAL length size.
    H264 {
        params: Vec<u8>,
        length_size: usize,
    },
    Hevc {
        params: Vec<u8>,
        length_size: usize,
    },
    Ivf {
        fourcc: [u8; 4],
        width: u16,
        height: u16,
        /// AV1: the av1C's config OBUs (a sequence header).
        av1_config: Option<Vec<u8>>,
    },
    /// The sequence header from the container, put before a picture that lacks one.
    Mpeg2 {
        seq: Vec<u8>,
    },
}

impl Decoder {
    /// Says why there can't be one.
    pub fn for_track(t: &Track) -> Result<Decoder, String> {
        let (w, h) = t
            .video
            .as_ref()
            .map(|v| (clamp16(v.width), clamp16(v.height)))
            .unwrap_or((0, 0));
        Ok(match t.codec {
            Codec::H264 => {
                let (nals, length_size) = h264_param_sets(&t.private)?;
                Decoder::H264 {
                    params: nal::annexb(&nals),
                    length_size,
                }
            }
            Codec::Hevc => {
                let (nals, length_size) = hevc_param_sets(&t.private)?;
                Decoder::Hevc {
                    params: nal::annexb(&nals),
                    length_size,
                }
            }
            Codec::Av1 => Decoder::Ivf {
                fourcc: *b"AV01",
                width: w,
                height: h,
                av1_config: av1_config_obus(&t.private),
            },
            Codec::Vp9 => Decoder::Ivf {
                fourcc: *b"VP90",
                width: w,
                height: h,
                av1_config: None,
            },
            Codec::Mpeg2 => Decoder::Mpeg2 {
                seq: t.private.to_vec(),
            },
            ref c => return Err(format!("no thumbnails for {c:?} video")),
        })
    }

    /// Key pictures (as the container holds them; None: it couldn't be read) to JPEGs. None
    /// when `stop` ended it.
    pub fn jpegs(&self, packets: &[Option<Vec<u8>>], stop: &dyn Fn() -> bool) -> Option<Decoded> {
        let units: Vec<Option<Vec<u8>>> = packets
            .iter()
            .map(|p| self.access_unit(p.as_deref()?))
            .collect();
        let whole: Vec<&[u8]> = units.iter().flatten().map(Vec::as_slice).collect();
        let (jpegs, runs) = self.batch_or_singly(&whole, stop)?;
        let mut jpegs = jpegs.into_iter();
        Some(Decoded {
            jpegs: units
                .iter()
                .map(|u| u.as_ref().and_then(|_| jpegs.next()?))
                .collect(),
            runs,
        })
    }

    fn batch_or_singly(
        &self,
        units: &[&[u8]],
        stop: &dyn Fn() -> bool,
    ) -> Option<(Vec<Option<Vec<u8>>>, usize)> {
        let mut runs = 0;
        if units.len() > 1 {
            runs += 1;
            let (well, jpegs) = self.run(units, stop)?;
            if well && jpegs.len() == units.len() {
                return Some((jpegs.into_iter().map(Some).collect(), runs));
            }
        }
        let mut out = Vec::with_capacity(units.len());
        for unit in units {
            runs += 1;
            out.push(self.run(&[unit], stop)?.1.into_iter().next());
        }
        Some((out, runs))
    }

    /// One ffmpeg run: whether it ended well, and the JPEGs it gave. None when stopped.
    fn run(&self, units: &[&[u8]], stop: &dyn Fn() -> bool) -> Option<(bool, Vec<Vec<u8>>)> {
        let mut cmd = ffmpeg::quiet();
        cmd.args(["-loglevel", "error"])
            .args(self.input_args())
            .args(["-i", "pipe:0", "-map", "0:v:0", "-an", "-sn", "-dn"])
            .args(["-vf", SCALE, "-fps_mode", "passthrough", "-q:v", QUALITY])
            .args(["-f", "image2pipe", "-vcodec", "mjpeg", "pipe:1"]);
        match ffmpeg::run(&mut cmd, Some(self.stream(units)), Some(LIMIT), stop) {
            Ok(out) => out.map(|o| (o.status.success(), split_jpegs(&o.stdout))),
            Err(_) => Some((false, Vec::new())),
        }
    }

    /// What ffmpeg's cropdetect says of one key picture: how much of the frame is picture and
    /// how much is black bars.
    pub fn black_bars(&self, packet: &[u8]) -> Option<String> {
        let input = self.stream(&[&self.access_unit(packet)?]);
        let mut cmd = ffmpeg::quiet();
        cmd.args(self.input_args())
            .args(["-i", "pipe:0", "-map", "0:v:0", "-frames:v", "1"])
            // The black level is a share of full white, so 10-bit pictures measure the same.
            // `skip=0`: it passes over the first two pictures unless told not to.
            .args(["-vf", "cropdetect=limit=0.094:round=2:skip=0"])
            .args(["-f", "null", "-"]);
        let out = ffmpeg::run(&mut cmd, Some(input), Some(LIMIT), &|| false).ok()??;
        Some(String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// ffmpeg's options for reading the stream from its stdin.
    fn input_args(&self) -> &'static [&'static str] {
        match self {
            Decoder::H264 { .. } => &["-flags", "low_delay", "-flags2", "+showall", "-f", "h264"],
            Decoder::Hevc { .. } => &["-f", "hevc"],
            Decoder::Ivf { .. } => &["-f", "ivf"],
            Decoder::Mpeg2 { .. } => &["-f", "mpegvideo"],
        }
    }

    /// A keyframe packet as the stream carries it; None when it doesn't parse.
    fn access_unit(&self, pkt: &[u8]) -> Option<Vec<u8>> {
        match self {
            Decoder::H264 {
                params,
                length_size,
            } => h264_access_unit(params, pkt, *length_size),
            Decoder::Hevc {
                params,
                length_size,
            } => hevc_access_unit(params, pkt, *length_size),
            Decoder::Ivf {
                av1_config: Some(cfg),
                ..
            } => av1_temporal_unit(cfg, pkt),
            Decoder::Ivf {
                fourcc: [b'A', b'V', b'0', b'1'],
                ..
            } => av1_temporal_unit(&[], pkt),
            Decoder::Ivf { .. } => (!pkt.is_empty()).then(|| pkt.to_vec()),
            Decoder::Mpeg2 { seq } => {
                if pkt.starts_with(&[0, 0, 1, 0xB3]) || seq.is_empty() {
                    Some(pkt.to_vec())
                } else {
                    Some([seq.as_slice(), pkt].concat())
                }
            }
        }
    }

    /// Access units joined into what ffmpeg reads.
    fn stream(&self, aus: &[&[u8]]) -> Vec<u8> {
        match self {
            Decoder::Ivf {
                fourcc,
                width,
                height,
                ..
            } => ivf(*fourcc, *width, *height, aus),
            _ => aus.concat(),
        }
    }
}

fn clamp16(v: u32) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

/// The NAL units of a packet: by `length_size`-byte lengths when they cover it exactly, else
/// by start codes.
fn split_nals(pkt: &[u8], length_size: usize) -> Option<Vec<&[u8]>> {
    let ranges = match nal::split_length_prefixed(pkt, length_size) {
        Some(r) => r,
        None if nal::starts_with_start_code(pkt) => nal::split_annexb(pkt),
        None => return None,
    };
    let nals: Vec<&[u8]> = ranges
        .into_iter()
        .map(|(s, e)| &pkt[s..e])
        .filter(|n| !n.is_empty())
        .collect();
    (!nals.is_empty()).then_some(nals)
}

fn join_annexb(params: &[u8], nals: &[&[u8]]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(params.len() + nals.iter().map(|n| n.len() + 4).sum::<usize>());
    out.extend_from_slice(params);
    for n in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(n);
    }
    out
}

/// SPS/PPS and the NAL length size from an H.264 track's setup bytes: an avcC record, or
/// start-code NAL units (length size 4 assumed for the packets, which may be either).
fn h264_param_sets(private: &[u8]) -> Result<(Vec<Vec<u8>>, usize), String> {
    if private.is_empty() {
        return Ok((Vec::new(), 4));
    }
    if nal::starts_with_start_code(private) {
        return Ok((annexb_nals(private), 4));
    }
    let avc = nal::parse_avcc(private).map_err(|e| e.to_string())?;
    let mut nals = avc.sps;
    nals.extend(avc.pps);
    Ok((nals, avc.length_size))
}

/// VPS/SPS/PPS (and prefix SEI) and the NAL length size from an HEVC track's setup bytes.
fn hevc_param_sets(private: &[u8]) -> Result<(Vec<Vec<u8>>, usize), String> {
    if private.is_empty() {
        return Ok((Vec::new(), 4));
    }
    if nal::starts_with_start_code(private) {
        return Ok((annexb_nals(private), 4));
    }
    let hvc = nal::parse_hvcc(private).map_err(|e| e.to_string())?;
    Ok((hvc.nals, hvc.length_size))
}

fn annexb_nals(b: &[u8]) -> Vec<Vec<u8>> {
    nal::split_annexb(b)
        .into_iter()
        .filter(|(s, e)| e > s)
        .map(|(s, e)| b[s..e].to_vec())
        .collect()
}

/// An H.264 keyframe in start codes, its parameter sets first.
fn h264_access_unit(params: &[u8], pkt: &[u8], length_size: usize) -> Option<Vec<u8>> {
    Some(join_annexb(params, &split_nals(pkt, length_size)?))
}

const HEVC_RASL_N: u8 = 8;
const HEVC_RASL_R: u8 = 9;
const HEVC_BLA_W_LP: u8 = 16;
const HEVC_CRA: u8 = 21;

fn hevc_type(nal: &[u8]) -> u8 {
    (nal[0] >> 1) & 0x3F
}

/// An HEVC keyframe in start codes, its parameter sets first, made to decode alone: a CRA
/// becomes BLA_W_LP (same slice syntax; the decoder then expects nothing before it) and RASL
/// pictures go.
fn hevc_access_unit(params: &[u8], pkt: &[u8], length_size: usize) -> Option<Vec<u8>> {
    let nals = split_nals(pkt, length_size)?;
    let mut owned: Vec<Vec<u8>> = Vec::with_capacity(nals.len());
    for n in nals {
        if n.len() < 2 {
            continue;
        }
        match hevc_type(n) {
            HEVC_RASL_N | HEVC_RASL_R => continue,
            HEVC_CRA => {
                let mut v = n.to_vec();
                v[0] = (v[0] & 0x81) | (HEVC_BLA_W_LP << 1);
                owned.push(v);
            }
            _ => owned.push(n.to_vec()),
        }
    }
    let refs: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
    (!refs.is_empty()).then(|| join_annexb(params, &refs))
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const TEMPORAL_DELIMITER: [u8; 2] = [(OBU_TEMPORAL_DELIMITER << 3) | 0x02, 0];

/// The config OBUs of an av1C record (4 bytes, then OBUs), when it has any.
fn av1_config_obus(private: &[u8]) -> Option<Vec<u8>> {
    (private.len() > 4 && private[0] == 0x81).then(|| private[4..].to_vec())
}

/// The OBUs of `data` as (type, start, end); None when they don't parse.
fn av1_obus(data: &[u8]) -> Option<Vec<(u8, usize, usize)>> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        let h = data[p];
        let kind = (h >> 3) & 0x0F;
        let ext = h & 0x04 != 0;
        let has_size = h & 0x02 != 0;
        let mut q = p + 1 + usize::from(ext);
        let end = if has_size {
            let mut size = 0u64;
            let mut i = 0;
            loop {
                let b = *data.get(q)?;
                size |= u64::from(b & 0x7F) << (7 * i);
                q += 1;
                i += 1;
                if b & 0x80 == 0 {
                    break;
                }
                if i == 8 {
                    return None;
                }
            }
            q.checked_add(usize::try_from(size).ok()?)?
        } else {
            data.len()
        };
        if end > data.len() || q > end {
            return None;
        }
        out.push((kind, p, end));
        p = end;
    }
    Some(out)
}

/// An AV1 keyframe as a full temporal unit: a temporal delimiter, the sequence header (from
/// `config` when the packet has none), then the packet's OBUs.
fn av1_temporal_unit(config: &[u8], pkt: &[u8]) -> Option<Vec<u8>> {
    let obus = av1_obus(pkt)?;
    let mut out = Vec::with_capacity(pkt.len() + config.len() + 2);
    out.extend_from_slice(&TEMPORAL_DELIMITER);
    if !obus.iter().any(|o| o.0 == OBU_SEQUENCE_HEADER) {
        out.extend_from_slice(config);
    }
    for (kind, s, e) in obus {
        if kind != OBU_TEMPORAL_DELIMITER {
            out.extend_from_slice(&pkt[s..e]);
        }
    }
    Some(out)
}

/// Frames in an IVF file (32-byte header, then 12 bytes before each frame), at 25 a second.
fn ivf(fourcc: [u8; 4], width: u16, height: u16, frames: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + frames.iter().map(|f| f.len() + 12).sum::<usize>());
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&fourcc);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&25u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for (i, f) in frames.iter().enumerate() {
        out.extend_from_slice(&(f.len() as u32).to_le_bytes());
        out.extend_from_slice(&(i as u64).to_le_bytes());
        out.extend_from_slice(f);
    }
    out
}

/// Splits a concatenated `image2pipe` MJPEG byte stream into individual JPEG images,
/// respecting JPEG marker segment lengths so `0xFF 0xD9` inside APPn/COM headers never
/// truncates a frame.
fn split_jpegs(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < raw.len() {
        if raw[i] != 0xFF || raw[i + 1] != 0xD8 {
            i += 1;
            continue;
        }
        let start = i;
        i += 2;
        let mut in_scan = false;
        while i + 1 < raw.len() {
            if !in_scan {
                if raw[i] != 0xFF {
                    i += 1;
                    continue;
                }
                while i + 1 < raw.len() && raw[i + 1] == 0xFF {
                    i += 1;
                }
                if i + 1 >= raw.len() {
                    break;
                }
                let marker = raw[i + 1];
                i += 2;
                if marker == 0xD9 {
                    out.push(raw[start..i].to_vec());
                    break;
                }
                if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                    continue;
                }
                if i + 1 >= raw.len() {
                    break;
                }
                let len = u16::from_be_bytes([raw[i], raw[i + 1]]) as usize;
                if len < 2 || i + len > raw.len() {
                    break;
                }
                i += len;
                if marker == 0xDA {
                    in_scan = true;
                }
            } else {
                if raw[i] == 0xFF {
                    let next = raw[i + 1];
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        i += 2;
                        continue;
                    }
                    if next == 0xD9 {
                        let end = i + 2;
                        out.push(raw[start..end].to_vec());
                        i = end;
                        break;
                    }
                    if next == 0xFF {
                        i += 1;
                        continue;
                    }
                    in_scan = false;
                    continue;
                }
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn is_cra(track: &Track, packet: &[u8]) -> bool {
        let (_, length_size) = hevc_param_sets(&track.private).unwrap();
        let nals = split_nals(packet, length_size).unwrap();
        nals.iter().any(|n| hevc_type(n) == HEVC_CRA)
    }

    /// An avcC record: version 1, profile/compat/level, 0xFC | (length_size - 1), SPS, PPS.
    fn avcc(length_size: u8, sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut b = vec![1, 0x64, 0, 0x1F, 0xFC | (length_size - 1), 0xE1];
        b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        b.extend_from_slice(sps);
        b.push(1);
        b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        b.extend_from_slice(pps);
        b
    }

    fn length_prefixed(size: usize, nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            let len = (n.len() as u32).to_be_bytes();
            out.extend_from_slice(&len[4 - size..]);
            out.extend_from_slice(n);
        }
        out
    }

    fn start_codes(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(n);
        }
        out
    }

    #[test]
    fn h264_avcc_keyframes_become_start_codes_after_their_parameter_sets() {
        let sps: &[u8] = &[0x67, 0x64, 0x00, 0x1F, 0xAC];
        let pps: &[u8] = &[0x68, 0xEE, 0x3C, 0x80];
        let sei: &[u8] = &[0x06, 0x05, 0x01, 0x80];
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x00, 0x03, 0x01];
        for size in [4usize, 2, 1] {
            let t = Track {
                id: 0,
                kind: shared::media::Kind::Video,
                codec: Codec::H264,
                codec_id: "V_MPEG4/ISO/AVC".into(),
                private: avcc(size as u8, sps, pps).into(),
                language: String::new(),
                name: String::new(),
                default: true,
                forced: false,
                hearing_impaired: false,
                commentary: false,
                video: None,
                audio: None,
            };
            let f = Decoder::for_track(&t).unwrap();
            let au = f.access_unit(&length_prefixed(size, &[sei, idr])).unwrap();
            assert_eq!(au, start_codes(&[sps, pps, sei, idr]), "length size {size}");
            assert_eq!(f.input_args().last(), Some(&"h264"));
        }
        // Parameter sets and packets already in start codes stay so.
        let (nals, ls) = h264_param_sets(&start_codes(&[sps, pps])).unwrap();
        assert_eq!((nals, ls), (vec![sps.to_vec(), pps.to_vec()], 4));
        let params = start_codes(&[sps, pps]);
        assert_eq!(
            h264_access_unit(&params, &start_codes(&[idr]), 4).unwrap(),
            start_codes(&[sps, pps, idr])
        );
        // A packet whose lengths run past its end and that has no start code is refused.
        assert!(h264_access_unit(&params, &[0, 0, 0, 50, 0x65, 1], 4).is_none());
        // A bad avcC is refused rather than guessed at.
        assert!(h264_param_sets(&[2, 0, 0]).is_err());
    }

    /// An hvcC record: 22 bytes of profile and such, then arrays of (type, NAL units).
    fn hvcc(length_size: u8, arrays: &[(u8, &[u8])]) -> Vec<u8> {
        let mut b = vec![0u8; 23];
        b[0] = 1;
        b[1] = 0x01; // Main
        b[12] = 93;
        b[21] = 0xFC | (length_size - 1);
        b[22] = arrays.len() as u8;
        for (kind, n) in arrays {
            b.push(0x80 | kind);
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&(n.len() as u16).to_be_bytes());
            b.extend_from_slice(n);
        }
        b
    }

    #[test]
    fn hevc_cra_keyframes_become_bla_and_rasl_pictures_go() {
        // Two-byte NAL headers: type << 1, then layer 0 / temporal id 1.
        let vps: &[u8] = &[32 << 1, 0x01, 0x0C, 0x01];
        let sps: &[u8] = &[33 << 1, 0x01, 0x01, 0x60];
        let pps: &[u8] = &[34 << 1, 0x01, 0xC1, 0x72];
        let sei: &[u8] = &[39 << 1, 0x01, 0x05, 0x10];
        let cra: &[u8] = &[HEVC_CRA << 1, 0x01, 0xAF, 0x00, 0x11];
        let rasl_n: &[u8] = &[HEVC_RASL_N << 1, 0x01, 0x02];
        let rasl_r: &[u8] = &[HEVC_RASL_R << 1, 0x01, 0x03];
        let idr: &[u8] = &[19 << 1, 0x01, 0xAF, 0x22];
        let private = hvcc(4, &[(32, vps), (33, sps), (34, pps)]);
        let (nals, ls) = hevc_param_sets(&private).unwrap();
        assert_eq!(ls, 4);
        assert_eq!(nals, vec![vps.to_vec(), sps.to_vec(), pps.to_vec()]);
        let params = nal::annexb(&nals);

        let pkt = length_prefixed(4, &[sei, cra, rasl_n, rasl_r]);
        let au = hevc_access_unit(&params, &pkt, 4).unwrap();
        let bla: &[u8] = &[HEVC_BLA_W_LP << 1, 0x01, 0xAF, 0x00, 0x11];
        assert_eq!(au, start_codes(&[vps, sps, pps, sei, bla]));
        // The forbidden bit and the top bit of the layer id survive the relabel.
        let mut odd = cra.to_vec();
        odd[0] |= 0x01;
        let au = hevc_access_unit(&[], &length_prefixed(4, &[&odd]), 4).unwrap();
        assert_eq!(au[4], (HEVC_BLA_W_LP << 1) | 0x01);
        // An IDR is left as it is; so is a stream in start codes with 2-byte lengths declared.
        let au = hevc_access_unit(&params, &start_codes(&[idr]), 2).unwrap();
        assert_eq!(au, start_codes(&[vps, sps, pps, idr]));
        // A 2-byte-length hvcC.
        let (_, ls) = hevc_param_sets(&hvcc(2, &[(32, vps)])).unwrap();
        assert_eq!(ls, 2);
        let au = hevc_access_unit(&[], &length_prefixed(2, &[cra]), 2).unwrap();
        assert_eq!(au, start_codes(&[bla]));
        // Nothing but RASL: nothing to decode.
        assert!(hevc_access_unit(&params, &length_prefixed(4, &[rasl_n]), 4).is_none());
    }

    #[test]
    fn av1_keyframes_become_whole_temporal_units_in_ivf() {
        let seq: &[u8] = &[(1 << 3) | 2, 3, 0xAA, 0xBB, 0xCC];
        let frame: &[u8] = &[(6 << 3) | 2, 2, 0x10, 0x20];
        let config = [&[0x81u8, 0x08, 0x0C, 0x00][..], seq].concat();
        assert_eq!(av1_config_obus(&config).as_deref(), Some(seq));
        assert_eq!(av1_config_obus(&[0x81, 0, 0, 0]), None);
        // A packet without a sequence header gets the av1C's.
        let tu = av1_temporal_unit(seq, frame).unwrap();
        assert_eq!(tu, [&TEMPORAL_DELIMITER[..], seq, frame].concat());
        // One with its own (and a delimiter) keeps its own, with one delimiter first.
        let pkt = [&TEMPORAL_DELIMITER[..], seq, frame].concat();
        assert_eq!(av1_temporal_unit(&[9, 9], &pkt).unwrap(), pkt);
        // An OBU running past the end doesn't parse.
        assert!(av1_temporal_unit(seq, &[(6 << 3) | 2, 9, 0]).is_none());
        // Multi-byte sizes.
        let big = [&[(6u8 << 3) | 2, 0x80 | 1, 1][..], &[7u8; 129]].concat();
        assert_eq!(av1_obus(&big).unwrap(), vec![(6, 0, big.len())]);

        let file = ivf(*b"AV01", 640, 360, &[&[1, 2, 3], &[4]]);
        assert_eq!(&file[..4], b"DKIF");
        assert_eq!(u16::from_le_bytes([file[6], file[7]]), 32);
        assert_eq!(&file[8..12], b"AV01");
        assert_eq!(u16::from_le_bytes([file[12], file[13]]), 640);
        assert_eq!(u16::from_le_bytes([file[14], file[15]]), 360);
        assert_eq!(u32::from_le_bytes(file[24..28].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(file[32..36].try_into().unwrap()), 3);
        assert_eq!(u64::from_le_bytes(file[36..44].try_into().unwrap()), 0);
        assert_eq!(&file[44..47], &[1, 2, 3]);
        assert_eq!(u32::from_le_bytes(file[47..51].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(file[51..59].try_into().unwrap()), 1);
        assert_eq!(file[59..], [4]);
    }
}
