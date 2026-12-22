//! Picture, sound and chapter details read straight from the file via `shared::container`
//! (no `ffprobe` needed). Produces the same `MInfo` JSON shape as the first server
//! and caches entries in `<state>/mediainfo.json` keyed by path, size and mtime.
//!
//! Probing is pure container parsing plus a look at the first packet of the main picture and
//! of each Dolby/DTS sound track: it never runs `ffmpeg`, so a library scan stays fast. A
//! film's active (letterboxed) aspect ratio needs decoded pictures; the background worker
//! finds it later with [`detect_active_aspect`] and keeps it beside the entry (`arv`).

use crate::json::Value;
use crate::pictures::strip::{polite_ffmpeg, run_preemptible, RunOutcome};
use shared::bytes::FileSource;
use shared::codec::{audio, nal};
use shared::container::{self, Demuxer};
use shared::media::{Codec, Color, Kind, MediaInfo, Track, TrackId};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// The version the first server wrote, `miVersion` (bumped to 8 for 10-bit/HDR/Atmos/full-lang).
pub const MI_VERSION: i64 = 8;
/// Entries of this older version are still shown while the background worker re-reads them.
pub const MI_LEGACY: i64 = 7;
/// The active-aspect method an entry's `ar` came from (`arv` beside it). An `ar` from an older
/// method (or none checked yet) is not shown until a film is looked at again.
pub const AR_VERSION: i64 = 2;

/// Probes a video file using `shared`'s container parser and returns an `MInfo` JSON object.
/// Returns `None` if the file isn't a recognised container or can't be opened. Never runs
/// `ffmpeg`.
pub fn probe_file(path: &Path, size: i64) -> Option<Value> {
    let src = Arc::new(FileSource::open(path.to_str()?).ok()?);
    let mut demux = container::open(src).ok()?;
    let first = first_packets(demux.as_mut());
    Some(from_media_info_with(demux.info(), path, size, &first))
}

/// Most packets read looking for the first of each track worth a look.
const FIRST_MAX_PACKETS: usize = 4000;
/// Most bytes read looking for them.
const FIRST_MAX_BYTES: usize = 48 << 20;

/// The first packet of the main picture (a keyframe, for HDR10+) and of each Dolby or DTS
/// sound track (Atmos, DTS-HD and DTS:X are told apart by their bitstreams).
fn first_packets(d: &mut dyn Demuxer) -> HashMap<TrackId, Vec<u8>> {
    let mut out = HashMap::new();
    let info = d.info();
    let video = info
        .of_kind(Kind::Video)
        .next()
        .filter(|t| matches!(t.codec, Codec::Hevc | Codec::Av1))
        .map(|t| t.id);
    let want: Vec<TrackId> = video
        .into_iter()
        .chain(
            info.of_kind(Kind::Audio)
                .filter(|t| matches!(t.codec, Codec::Dts | Codec::TrueHd | Codec::Eac3))
                .map(|t| t.id),
        )
        .collect();
    if want.is_empty() {
        return out;
    }
    d.select(&want);
    let mut bytes = 0usize;
    for _ in 0..FIRST_MAX_PACKETS {
        let Ok(p) = d.read() else { break };
        bytes += p.data.len();
        let wanted = want.contains(&p.track) && !out.contains_key(&p.track);
        if wanted && (Some(p.track) != video || p.key) {
            out.insert(p.track, p.data);
        }
        if out.len() == want.len() || bytes > FIRST_MAX_BYTES {
            break;
        }
    }
    out
}

/// Converts a parsed `shared::media::MediaInfo` into the `MInfo` JSON object the apps expect.
pub fn from_media_info(info: &MediaInfo, path: &Path, size: i64) -> Value {
    from_media_info_with(info, path, size, &HashMap::new())
}

/// `from_media_info`, with the first packet of some tracks (`first_packets`) to look into.
fn from_media_info_with(
    info: &MediaInfo,
    path: &Path,
    size: i64,
    first: &HashMap<TrackId, Vec<u8>>,
) -> Value {
    let mut out = Value::obj();
    let first_of = |t: &Track| first.get(&t.id).map(Vec::as_slice);

    let video = info.of_kind(Kind::Video).next();
    let audios: Vec<&Track> = info.of_kind(Kind::Audio).collect();
    let subs: Vec<&Track> = info.of_kind(Kind::Subtitle).collect();

    if let Some(vt) = video {
        if let Some(vp) = &vt.video {
            let res = resolution_label(vp.width, vp.height);
            if !res.is_empty() {
                out.push("res", res);
            }
            let plus = first_of(vt).is_some_and(hdr10_plus) || hdr10_plus(&vt.private);
            if let Some(hdr) = hdr_label(vp.color, vp.dovi.as_ref().map(|d| d.label()), plus) {
                out.push("hdr", hdr);
            }
        }
    }

    let dur = info
        .duration
        .map(|u| u.0 as f64 / 1_000_000.0)
        .filter(|&d| d > 0.0);

    if let Some(d) = dur {
        if size > 0 {
            let mbps = ((size as f64 * 8.0) / (d * 1_000_000.0) * 10.0).round() / 10.0;
            if mbps > 0.0 {
                out.push("mbps", mbps);
            }
        }
    }

    if let Some(def_audio) = audios.iter().find(|t| t.default).or_else(|| audios.first()) {
        let label = audio_summary(def_audio, first_of(def_audio));
        if !label.is_empty() {
            out.push("audio", label);
        }
    }

    if let Some(vt) = video {
        let (vc, vbits) = video_codec_and_bits(vt);
        if !vc.is_empty() {
            out.push("vcodec", vc);
        }
        if let Some(bits) = vbits {
            out.push("vbits", bits);
        }
    }

    if !audios.is_empty() {
        let tracks: Vec<Value> = audios
            .iter()
            .map(|t| {
                let s = audio_summary(t, first_of(t));
                let lang = crate::library::names::lang_name(&t.language);
                if lang.is_empty() || lang.eq_ignore_ascii_case("Unknown") {
                    Value::from(s)
                } else {
                    Value::from(format!("{s} · {lang}"))
                }
            })
            .collect();
        out.push("tracks", Value::Arr(tracks));

        if audios.iter().any(|t| !t.name.is_empty()) {
            let titles: Vec<Value> = audios
                .iter()
                .map(|t| Value::from(t.name.as_str()))
                .collect();
            out.push("track_titles", Value::Arr(titles));
        }
    }

    if !subs.is_empty() {
        let mut langs: Vec<String> = Vec::new();
        for s in &subs {
            let name = crate::library::names::lang_name(&s.language);
            if name.is_empty() || name.eq_ignore_ascii_case("Unknown") {
                continue;
            }
            let l = name.to_string();
            if !langs.contains(&l) {
                langs.push(l);
            }
        }
        if !langs.is_empty() {
            out.push(
                "subs",
                Value::Arr(langs.into_iter().map(Value::from).collect()),
            );
        }
    }

    if let Some(d) = dur {
        out.push("dur", (d * 1000.0).round() / 1000.0);
    }

    if let Some(vt) = video {
        if let Some(vp) = &vt.video {
            if let Some(fps) = vp.fps.filter(|&f| f > 0.0) {
                out.push("fps", (fps * 1000.0).round() / 1000.0);
            }
            if vp.width > 0 {
                out.push("w", vp.width as i64);
            }
            if vp.height > 0 {
                out.push("h", vp.height as i64);
            }
        }
    }

    if !info.chapters.is_empty() {
        let chs: Vec<Value> = info
            .chapters
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let start = (c.start.0 as f64 / 1_000_000.0 * 1000.0).round() / 1000.0;
                let end = info
                    .chapters
                    .get(i + 1)
                    .map(|n| (n.start.0 as f64 / 1_000_000.0 * 1000.0).round() / 1000.0)
                    .or_else(|| dur.map(|d| (d * 1000.0).round() / 1000.0))
                    .unwrap_or(start);
                let mut o = Value::obj();
                o.push("start", start);
                o.push("end", end);
                o.push("title", c.title.as_str());
                o
            })
            .collect();
        out.push("chapters", Value::Arr(chs));
    }

    let container_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| info.container.to_string());
    if !container_ext.is_empty() {
        out.push("container", container_ext);
    }

    if let Some(first) = audios.first() {
        out.push("acodec", codec_short(&first.codec));
        let acodecs: Vec<Value> = audios
            .iter()
            .map(|t| Value::from(codec_short(&t.codec)))
            .collect();
        out.push("acodecs", Value::Arr(acodecs));
    }

    if subs
        .iter()
        .any(|s| matches!(s.codec, Codec::Pgs | Codec::VobSub))
    {
        out.push("pgs", true);
    }

    out
}

fn resolution_label(w: u32, h: u32) -> String {
    if w >= 3000 || h >= 1600 {
        "4K".into()
    } else if w >= 1800 || h >= 900 {
        "1080p".into()
    } else if w >= 1100 || h >= 600 {
        "720p".into()
    } else if h > 0 {
        format!("{h}p")
    } else {
        String::new()
    }
}

fn hdr_label(color: Color, dovi_label: Option<String>, hdr10_plus: bool) -> Option<String> {
    if let Some(dv) = dovi_label {
        return Some(format!("Dolby Vision {dv}"));
    }
    match color.transfer {
        Color::TRANSFER_PQ if hdr10_plus => Some("HDR10+".into()),
        Color::TRANSFER_PQ => Some("HDR10".into()),
        Color::TRANSFER_HLG => Some("HLG".into()),
        _ => None,
    }
}

/// Whether `data` (a keyframe, or codec private data) carries HDR10+ dynamic metadata: an
/// ITU-T T.35 message from Samsung (country 0xB5, provider 0x003C, oriented code 0x0001) for
/// SMPTE ST 2094-40 (application 4). The bytes hold no `00 00`, so no emulation prevention
/// byte can split them.
pub fn hdr10_plus(data: &[u8]) -> bool {
    data.windows(6)
        .any(|w| w == [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04])
}

fn video_codec_and_bits(vt: &Track) -> (String, Option<i64>) {
    match vt.codec {
        Codec::Hevc => {
            if let Ok(hvc) = nal::parse_hvcc(&vt.private) {
                let bits = if hvc.profile == 2 && hvc.bit_depth < 10 {
                    10
                } else {
                    hvc.bit_depth as i64
                };
                let label = if hvc.profile == 2 || bits == 10 {
                    "HEVC Main 10"
                } else {
                    "HEVC"
                };
                (label.into(), Some(bits))
            } else {
                ("HEVC".into(), None)
            }
        }
        Codec::H264 => {
            if let Ok(avc) = nal::parse_avcc(&vt.private) {
                let from_sps = avc.sps.iter().find_map(|s| h264_sps_bit_depth(s));
                let bits = from_sps.unwrap_or(match avc.profile {
                    110 | 122 | 244 => 10,
                    _ => 8,
                });
                let label = match avc.profile {
                    122 => "H.264 High 4:2:2",
                    244 => "H.264 High 4:4:4",
                    _ if avc.profile == 110 || bits >= 10 => "H.264 High 10",
                    _ => "H.264",
                };
                (label.into(), Some(bits as i64))
            } else {
                ("H.264".into(), None)
            }
        }
        Codec::Av1 => (vt.codec.label(), av1_bit_depth(&vt.private).map(i64::from)),
        Codec::Vp9 => (vt.codec.label(), vp9_bit_depth(&vt.private).map(i64::from)),
        _ => (vt.codec.label(), None),
    }
}

/// An H.264 SPS NAL unit's luma bit depth (8 for profiles that can't say otherwise).
fn h264_sps_bit_depth(nal: &[u8]) -> Option<u8> {
    if nal.len() < 4 || (nal[0] & 0x80) != 0 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    let data = unescape_rbsp(&nal[1..]);
    let mut r = Bits::new(&data);
    let profile = r.bits(8)?;
    r.bits(16)?; // constraint flags, level_idc
    r.ue()?; // seq_parameter_set_id
    if !matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        return Some(8);
    }
    if r.ue()? == 3 {
        r.bits(1)?; // separate_colour_plane_flag
    }
    let luma_minus8 = r.ue()?;
    (luma_minus8 <= 6).then_some(8 + luma_minus8 as u8)
}

/// An `av1C` record's bit depth (`high_bitdepth`, `twelve_bit`).
fn av1_bit_depth(c: &[u8]) -> Option<u8> {
    if c.len() < 4 || c[0] != 0x81 {
        return None;
    }
    Some(match (c[2] & 0x40 != 0, c[2] & 0x20 != 0) {
        (true, true) => 12,
        (true, false) => 10,
        _ => 8,
    })
}

/// VP9's bit depth: from MP4's `vpcC` (version 1, flags, profile, level, depth in the high
/// nibble) or Matroska's codec private feature list (id 3).
fn vp9_bit_depth(c: &[u8]) -> Option<u8> {
    if c.len() >= 7 && c[0] == 1 && c[1..4] == [0, 0, 0] {
        let d = c[6] >> 4;
        return matches!(d, 8 | 10 | 12).then_some(d);
    }
    let mut i = 0;
    while i + 2 <= c.len() {
        let (id, len) = (c[i], c[i + 1] as usize);
        let v = c.get(i + 2..i + 2 + len)?;
        if id == 3 && len == 1 && matches!(v[0], 8 | 10 | 12) {
            return Some(v[0]);
        }
        i += 2 + len;
    }
    None
}

/// Drops H.264/HEVC emulation prevention bytes (`00 00 03` → `00 00`).
fn unescape_rbsp(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

/// A big-endian bit reader with Exp-Golomb codes.
struct Bits<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Bits<'a> {
        Bits { d, at: 0 }
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.d.get(self.at / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
}

fn has_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == word)
}

/// What a TrueHD access unit says: Atmos when its major sync announces the fourth substream
/// (the 16-channel presentation that carries the objects).
pub fn truehd_atmos(au: &[u8]) -> bool {
    // 4 bytes of access unit header, then the major sync: F8 72 6F BA (TrueHD), 4 bytes of
    // format info, signature B7 52, flags, reserved, rate; then substreams (high nibble) and
    // substream info.
    if au.len() < 22 || au[4..8] != [0xF8, 0x72, 0x6F, 0xBA] || au[12..14] != [0xB7, 0x52] {
        return false;
    }
    let substreams = au[20] >> 4;
    let info = au[21];
    substreams >= 4 || info & 0x80 != 0
}

/// What a DTS frame carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsKind {
    /// Lossless with DTS:X objects.
    X,
    /// DTS-HD Master Audio (lossless extension).
    Ma,
    /// DTS-HD High Resolution Audio (XBR or X96 extension).
    Hra,
    /// DTS Express (LBR only).
    Express,
    /// A core with the 6.1 extension (XCh), no DTS-HD substream.
    Es,
    /// A plain core.
    Core,
}

fn has_sync(f: &[u8], sync: [u8; 4]) -> bool {
    f.windows(4).any(|w| w == sync)
}

/// Reads what a DTS frame (core and/or extension substream) carries. None when `f` isn't one.
pub fn dts_kind(f: &[u8]) -> Option<DtsKind> {
    const CORE: [u8; 4] = [0x7F, 0xFE, 0x80, 0x01];
    const XLL: [u8; 4] = [0x41, 0xA2, 0x95, 0x47];
    const XLL_X: [u8; 4] = [0x02, 0x00, 0x08, 0x50];
    const XLL_X_IMAX: [u8; 4] = [0xF1, 0x40, 0x00, 0xD0];
    const XBR: [u8; 4] = [0x65, 0x5E, 0x31, 0x5E];
    const X96: [u8; 4] = [0x1D, 0x95, 0xF2, 0x62];
    const LBR: [u8; 4] = [0x0A, 0x80, 0x19, 0x21];
    const XCH: [u8; 4] = [0x5A, 0x5A, 0x5A, 0x5A];
    let core = f.starts_with(&CORE);
    let exss = audio::dts_exss(f);
    if !core && !f.starts_with(&[0x64, 0x58, 0x20, 0x25]) {
        return None;
    }
    if exss && has_sync(f, XLL) {
        if has_sync(f, XLL_X) || has_sync(f, XLL_X_IMAX) {
            return Some(DtsKind::X);
        }
        return Some(DtsKind::Ma);
    }
    if exss && (has_sync(f, XBR) || has_sync(f, X96)) {
        return Some(DtsKind::Hra);
    }
    if exss && has_sync(f, LBR) {
        return Some(DtsKind::Express);
    }
    if exss {
        return Some(DtsKind::Hra);
    }
    Some(if has_sync(f, XCH) {
        DtsKind::Es
    } else {
        DtsKind::Core
    })
}

fn dts_label(t: &Track, lower: &str, first: Option<&[u8]>) -> &'static str {
    if t.codec_id.eq_ignore_ascii_case("dtsx") || lower.contains("dts:x") || lower.contains("dts-x")
    {
        return "DTS:X";
    }
    // The bitstream knows best; a title may say "MA" of a core-only track.
    match first.and_then(dts_kind) {
        Some(DtsKind::X) => return "DTS:X",
        Some(DtsKind::Ma) => return "DTS-HD MA",
        Some(DtsKind::Hra) => return "DTS-HD HRA",
        Some(DtsKind::Express) => return "DTS Express",
        Some(DtsKind::Es) => return "DTS-ES",
        Some(DtsKind::Core) => return "DTS",
        None => {}
    }
    if lower.contains("dts-hd ma")
        || lower.contains("master audio")
        || has_word(lower, "ma")
        || matches!(t.codec_id.as_str(), "dtsl" | "A_DTS/LOSSLESS")
    {
        return "DTS-HD MA";
    }
    if lower.contains("high resolution") || has_word(lower, "hra") || t.codec_id == "dtsh" {
        return "DTS-HD HRA";
    }
    if lower.contains("express") || matches!(t.codec_id.as_str(), "dtse" | "A_DTS/EXPRESS") {
        return "DTS Express";
    }
    if lower.contains("dts-es") || lower.contains("dts es") {
        return "DTS-ES";
    }
    let ch = t.audio.as_ref().map_or(0, |a| a.channels);
    match ch {
        // A DTS core carries at most 6.1: 7.1 is DTS-HD; 6.1 without one is DTS-ES.
        c if c >= 8 => "DTS-HD MA",
        7 => "DTS-ES",
        _ => "DTS",
    }
}

fn audio_summary(t: &Track, first: Option<&[u8]>) -> String {
    let lower = t.name.to_ascii_lowercase();
    let atmos = lower.contains("atmos");
    let base = match &t.codec {
        Codec::TrueHd if atmos || first.is_some_and(truehd_atmos) => "TrueHD Atmos".into(),
        Codec::Eac3 if atmos || first.is_some_and(audio::eac3_atmos) => "DD+ Atmos".into(),
        Codec::Dts => dts_label(t, &lower, first).into(),
        c => c.label(),
    };
    let ch = t.audio.as_ref().map_or(0, |a| a.channels);
    let ch_label = match ch {
        0 => "",
        1 => "mono",
        2 => "stereo",
        6 => "5.1",
        7 => "6.1",
        8 => "7.1",
        _ => "",
    };
    if ch_label.is_empty() {
        base
    } else {
        format!("{base} {ch_label}")
    }
}

// ---------- Active aspect ratio (background worker only) ----------

/// What looking at a film's pictures found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Aspect {
    /// The picture is letterboxed to this ratio throughout.
    Ratio(f64),
    /// The container's ratio is the picture's (full frame, or it changes: IMAX).
    Container,
    /// Playback started: try again later.
    Preempted,
}

/// How many pictures are looked at, spread over 12%..88% of the film.
pub const ASPECT_SAMPLES: usize = 11;

/// When the samples are taken (seconds), avoiding logos at the start and credits at the end.
pub fn aspect_sample_times(dur: f64) -> Vec<f64> {
    (0..ASPECT_SAMPLES)
        .map(|i| dur * (0.12 + 0.76 * i as f64 / (ASPECT_SAMPLES - 1) as f64))
        .collect()
}

/// Whether a film of this size and length is worth looking at: HD or larger, about 16:9
/// coded (a 2.39:1 encode carries its own ratio), a minute or longer.
pub fn aspect_worth_checking(w: u32, h: u32, dur: f64) -> bool {
    if w < 1280 || h < 720 || dur < 60.0 {
        return false;
    }
    (1.65..=1.85).contains(&(w as f64 / h as f64))
}

/// Finds a film's active aspect ratio from `ASPECT_SAMPLES` single keyframes (ffmpeg's
/// `cropdetect`, at the lowest priority), yielding the moment `busy()` says playback started.
pub fn detect_active_aspect(
    path: &Path,
    w: u32,
    h: u32,
    dur: f64,
    busy: &dyn Fn() -> bool,
) -> Aspect {
    if !crate::playing::audio_decode::available() || !aspect_worth_checking(w, h, dur) {
        return Aspect::Container;
    }
    let mut boxes = Vec::with_capacity(ASPECT_SAMPLES);
    for t in aspect_sample_times(dur) {
        let mut cmd = polite_ffmpeg();
        cmd.args([
            "-loglevel",
            "info",
            "-noaccurate_seek",
            "-skip_frame:v",
            "nokey",
            "-ss",
            &format!("{t:.3}"),
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:V:0",
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            "1",
            "-vf",
            "cropdetect=limit=0.095:round=2:reset=0:skip=0",
            "-f",
            "null",
            "-",
        ]);
        let out = match run_preemptible(&mut cmd, false, true, busy) {
            Ok(RunOutcome::Done(out)) => out,
            Ok(RunOutcome::Preempted) => return Aspect::Preempted,
            Err(_) => continue,
        };
        if !out.status.success() {
            continue;
        }
        if let Some(b) = parse_cropdetect(&String::from_utf8_lossy(&out.stderr), w, h) {
            boxes.push(b);
        }
    }
    match aspect_verdict(&boxes, w, h) {
        Some(ar) => Aspect::Ratio(ar),
        None => Aspect::Container,
    }
}

/// Parses `(x1, x2, y1, y2)` from an `ffmpeg cropdetect` log line; rejects all-black or
/// out-of-bounds frames.
fn parse_cropdetect(log: &str, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let field = |l: &str, key: &str| -> Option<i64> {
        let rest = &l[l.find(key)? + key.len()..];
        rest.split_whitespace().next()?.parse().ok()
    };
    for line in log.lines() {
        if !line.contains("cropdetect") {
            continue;
        }
        let (Some(x1), Some(x2), Some(y1), Some(y2)) = (
            field(line, "x1:"),
            field(line, "x2:"),
            field(line, "y1:"),
            field(line, "y2:"),
        ) else {
            continue;
        };
        if x1 >= 0 && y1 >= 0 && x1 <= x2 && y1 <= y2 && (x2 as u32) < w && (y2 as u32) < h {
            return Some((x1 as u32, x2 as u32, y1 as u32, y2 as u32));
        }
    }
    None
}

/// A sample this close to the container's height (1.78:1, or IMAX's 1.90:1 inside 16:9) is
/// full frame.
const FULL_FRAME_MAX_RATIO: f64 = 1.93;

/// The film's active ratio from its samples, or None for the container's: too few samples,
/// all full frame, or a mix of full-frame and letterboxed samples (an IMAX film whose ratio
/// changes from scene to scene must not be shown cropped).
fn aspect_verdict(boxes: &[(u32, u32, u32, u32)], w: u32, h: u32) -> Option<f64> {
    if boxes.len() < 5 || w == 0 || h == 0 {
        return None;
    }
    let ratio = |b: &(u32, u32, u32, u32)| w as f64 / (b.3 - b.2 + 1) as f64;
    let full = boxes.iter().any(|b| ratio(b) <= FULL_FRAME_MAX_RATIO);
    let boxed = boxes.iter().any(|b| ratio(b) > FULL_FRAME_MAX_RATIO);
    if full || !boxed {
        return None;
    }
    let ar = active_aspect_from_boxes(boxes, w, h)?;
    // Only a ratio the container doesn't already say is worth showing.
    ((ar - w as f64 / h as f64).abs() > 0.05).then_some(ar)
}

/// Computes the letterboxed active aspect ratio from the bounding-box union of valid
/// `cropdetect` samples (requiring at least 3 samples and symmetric top/bottom bars). A dark
/// frame crops tighter than the picture; the union recovers the picture's true height.
fn active_aspect_from_boxes(boxes: &[(u32, u32, u32, u32)], w: u32, h: u32) -> Option<f64> {
    if boxes.len() < 3 || w == 0 || h == 0 {
        return None;
    }
    let min_x1 = boxes.iter().map(|b| b.0).min()?;
    let max_x2 = boxes.iter().map(|b| b.1).max()?;
    let min_y1 = boxes.iter().map(|b| b.2).min()?;
    let max_y2 = boxes.iter().map(|b| b.3).max()?;
    let active_w = max_x2 - min_x1 + 1;
    let active_h = max_y2 - min_y1 + 1;
    let top = min_y1;
    let bottom = h - 1 - max_y2;
    if active_w + 16 < w || (top as i64 - bottom as i64).abs() > 16 || top < h / 25 {
        return None;
    }
    let ar = w as f64 / active_h as f64;
    if !(1.82..=2.60).contains(&ar) {
        return None;
    }
    Some((ar * 100.0).round() / 100.0)
}

/// What one background mediainfo pass did: entries updated (v7→v8 or active aspect), and
/// whether more items remain (because playback preempted the pass).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AspectPass {
    pub done: usize,
    pub more: bool,
}

/// Upgrades legacy (`MI_LEGACY`) mediainfo entries to `MI_VERSION` and computes active
/// aspect ratio (`ar` + `arv`) for **movies only** (never TV episodes), saving incrementally
/// per file and invoking `on_update` whenever visible catalog metadata changed.
pub fn fill_missing(
    state: &Path,
    cat: &crate::library::catalog::Catalog,
    busy: &dyn Fn() -> bool,
    on_update: &dyn Fn(),
) -> AspectPass {
    let mut pass = AspectPass::default();
    // Each update rescans the library: done at most once a minute, and once at the end.
    let mut dirty = false;
    let mut shown = std::time::Instant::now();
    let changed = |dirty: &mut bool, shown: &mut std::time::Instant| {
        *dirty = true;
        if shown.elapsed() >= std::time::Duration::from_secs(60) {
            on_update();
            *dirty = false;
            *shown = std::time::Instant::now();
        }
    };
    let ffmpeg_ok = crate::playing::audio_decode::available();
    let saved = crate::library::catalog::read_mediainfo_map(state);

    for it in cat.items() {
        let Some(file) = it.file.as_deref() else {
            continue;
        };
        let Some(key) = file.to_str() else {
            continue;
        };
        let entry = saved
            .get(key)
            .filter(|e| e.n("size") as i64 == it.size && e.n("mtime") as i64 == it.added);
        let entry_v = entry.map_or(0, |e| e.n("v") as i64);
        let entry_arv = entry.map_or(0, |e| e.n("arv") as i64);

        let need_upgrade = entry.is_none() || entry_v != MI_VERSION;
        let is_movie = it.kind == crate::library::catalog::Kind::Movie;
        let need_ar = is_movie && ffmpeg_ok && entry_arv != AR_VERSION;

        if !need_upgrade && !need_ar {
            continue;
        }
        if busy() {
            pass.more = true;
            break;
        }

        let mut upgraded = false;
        let mut info = if need_upgrade {
            match probe_file(file, it.size) {
                Some(fresh) => {
                    upgraded = true;
                    fresh
                }
                None => continue,
            }
        } else {
            match entry
                .and_then(|e| e.get("info"))
                .filter(|v| matches!(v, Value::Obj(_)))
            {
                Some(v) => v.clone(),
                None => match probe_file(file, it.size) {
                    Some(fresh) => {
                        upgraded = true;
                        fresh
                    }
                    None => continue,
                },
            }
        };

        if !need_ar {
            if upgraded {
                let keep_arv = (entry_arv == AR_VERSION).then_some(AR_VERSION);
                crate::library::catalog::save_mediainfo_entries(
                    state,
                    &[(key.to_string(), it.size, it.added, info, keep_arv)],
                );
                changed(&mut dirty, &mut shown);
                pass.done += 1;
            }
            continue;
        }

        let w = info.n("w") as u32;
        let h = info.n("h") as u32;
        let dur = info.n("dur");
        match detect_active_aspect(file, w, h, dur, busy) {
            Aspect::Preempted => {
                if upgraded {
                    crate::library::catalog::save_mediainfo_entries(
                        state,
                        &[(key.to_string(), it.size, it.added, info, None)],
                    );
                    changed(&mut dirty, &mut shown);
                    pass.done += 1;
                }
                pass.more = true;
                break;
            }
            Aspect::Ratio(ar) => {
                info.set("ar", ar);
                crate::library::catalog::save_mediainfo_entries(
                    state,
                    &[(key.to_string(), it.size, it.added, info, Some(AR_VERSION))],
                );
                changed(&mut dirty, &mut shown);
                pass.done += 1;
            }
            Aspect::Container => {
                let had_ar = info.get("ar").is_some();
                info.remove("ar");
                crate::library::catalog::save_mediainfo_entries(
                    state,
                    &[(key.to_string(), it.size, it.added, info, Some(AR_VERSION))],
                );
                if upgraded || had_ar {
                    changed(&mut dirty, &mut shown);
                }
                pass.done += 1;
            }
        }
    }

    if dirty {
        on_update();
    }
    pass
}

fn codec_short(c: &Codec) -> &'static str {
    match c {
        Codec::Aac => "aac",
        Codec::Ac3 => "ac3",
        Codec::Eac3 => "eac3",
        Codec::TrueHd => "truehd",
        Codec::Dts => "dts",
        Codec::Flac => "flac",
        Codec::Opus => "opus",
        Codec::Vorbis => "vorbis",
        Codec::Mp3 => "mp3",
        Codec::Pcm { .. } => "pcm",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::media::{AudioParams, Chapter, Dovi, VideoParams};
    use shared::Us;
    use std::sync::Arc;

    fn hvcc_with_profile(profile: u8, luma_minus8: u8) -> Arc<[u8]> {
        let mut b = vec![0u8; 23];
        b[0] = 1;
        b[1] = profile & 0x1F;
        b[17] = 0xF8 | (luma_minus8 & 0x07);
        b[21] = 0xFF;
        Arc::from(b)
    }

    fn avcc_with_profile(profile: u8) -> Arc<[u8]> {
        Arc::from([1u8, profile, 0, 41, 0xFF, 0xE0, 0])
    }

    fn audio_track(
        id: u32,
        codec: Codec,
        codec_id: &str,
        lang: &str,
        name: &str,
        channels: u16,
    ) -> Track {
        Track {
            id,
            kind: Kind::Audio,
            codec,
            codec_id: codec_id.into(),
            private: Arc::from([]),
            language: lang.into(),
            name: name.into(),
            default: id == 1,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(AudioParams {
                sample_rate: 48_000,
                channels,
                bits: 24,
            }),
        }
    }

    #[test]
    fn builds_minfo_from_coreplayer_metadata() {
        let mi = MediaInfo {
            container: "matroska",
            duration: Some(Us::from_secs(7200)),
            seekable: true,
            title: Some("Sample".into()),
            chapters: vec![Chapter {
                start: Us::from_secs(90),
                title: "Opening".into(),
            }],
            tracks: vec![
                Track {
                    id: 0,
                    kind: Kind::Video,
                    codec: Codec::Hevc,
                    codec_id: "V_MPEGH/ISO/HEVC".into(),
                    private: hvcc_with_profile(2, 2),
                    language: String::new(),
                    name: String::new(),
                    default: true,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    video: Some(VideoParams {
                        width: 3840,
                        height: 2160,
                        display: None,
                        fps: Some(23.976),
                        color: Color {
                            primaries: 9,
                            transfer: Color::TRANSFER_PQ,
                            matrix: 9,
                            range: 1,
                        },
                        hdr: None,
                        dovi: Some(Dovi {
                            version_major: 1,
                            version_minor: 0,
                            profile: 8,
                            level: 6,
                            rpu: true,
                            el: false,
                            bl: true,
                            bl_compat_id: 1,
                        }),
                    }),
                    audio: None,
                },
                audio_track(1, Codec::Dts, "A_DTS", "en", "DTS-HD MA", 6),
                audio_track(2, Codec::TrueHd, "A_TRUEHD", "hi", "TrueHD Atmos 7.1", 8),
                audio_track(3, Codec::Eac3, "A_EAC3", "fr", "DD+ with Atmos", 6),
                audio_track(4, Codec::Dts, "A_DTS", "de", "Main Audio", 6),
                audio_track(5, Codec::Dts, "A_DTS", "en", "DTS:X Master", 8),
                audio_track(6, Codec::Aac, "A_AAC", "ja", "", 2),
                audio_track(7, Codec::Ac3, "A_AC3", "und", "", 1),
                Track {
                    id: 8,
                    kind: Kind::Subtitle,
                    codec: Codec::Pgs,
                    codec_id: "S_HDMV/PGS".into(),
                    private: Arc::from([]),
                    language: "en".into(),
                    name: String::new(),
                    default: false,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    video: None,
                    audio: None,
                },
                Track {
                    id: 9,
                    kind: Kind::Subtitle,
                    codec: Codec::Srt,
                    codec_id: "S_TEXT/UTF8".into(),
                    private: Arc::from([]),
                    language: "eng".into(),
                    name: String::new(),
                    default: false,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    video: None,
                    audio: None,
                },
                Track {
                    id: 10,
                    kind: Kind::Subtitle,
                    codec: Codec::Srt,
                    codec_id: "S_TEXT/UTF8".into(),
                    private: Arc::from([]),
                    language: "hi".into(),
                    name: String::new(),
                    default: false,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    video: None,
                    audio: None,
                },
                Track {
                    id: 11,
                    kind: Kind::Subtitle,
                    codec: Codec::Srt,
                    codec_id: "S_TEXT/UTF8".into(),
                    private: Arc::from([]),
                    language: "und".into(),
                    name: String::new(),
                    default: false,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    video: None,
                    audio: None,
                },
            ],
        };
        let v = from_media_info(&mi, Path::new("/srv/Movies/Sample.mkv"), 18_000_000_000);
        assert_eq!(v.s("res"), "4K");
        assert_eq!(v.s("hdr"), "Dolby Vision 8.1");
        assert_eq!(v.s("vcodec"), "HEVC Main 10");
        assert_eq!(v.n("vbits") as i64, 10);
        assert_eq!(v.s("audio"), "DTS-HD MA 5.1");
        assert_eq!(v.s("acodec"), "dts");
        assert_eq!(v.s("container"), "mkv");
        assert_eq!(v.get("pgs").and_then(Value::bool), Some(true));
        assert_eq!(v.n("w") as i64, 3840);
        assert_eq!(v.n("h") as i64, 2160);
        assert_eq!(v.n("mbps"), 20.0);
        assert_eq!(v.get("chapters").unwrap().arr().len(), 1);

        let tracks: Vec<&str> = v
            .get("tracks")
            .unwrap()
            .arr()
            .iter()
            .filter_map(Value::str)
            .collect();
        assert_eq!(
            tracks,
            vec![
                "DTS-HD MA 5.1 · English",
                "TrueHD Atmos 7.1 · Hindi",
                "DD+ Atmos 5.1 · French",
                "DTS 5.1 · German",
                "DTS:X 7.1 · English",
                "AAC stereo · Japanese",
                "DD mono",
            ]
        );
        let subs: Vec<&str> = v
            .get("subs")
            .unwrap()
            .arr()
            .iter()
            .filter_map(Value::str)
            .collect();
        assert_eq!(subs, vec!["English", "Hindi"]);
    }

    #[test]
    fn video_bit_depth_and_hdr_labels() {
        let mut t = Track {
            id: 0,
            kind: Kind::Video,
            codec: Codec::Hevc,
            codec_id: "V_MPEGH/ISO/HEVC".into(),
            private: hvcc_with_profile(1, 0),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: Some(VideoParams {
                width: 1920,
                height: 1080,
                display: None,
                fps: Some(24.0),
                color: Color {
                    primaries: 9,
                    transfer: Color::TRANSFER_PQ,
                    matrix: 9,
                    range: 1,
                },
                hdr: None,
                dovi: None,
            }),
            audio: None,
        };
        assert_eq!(video_codec_and_bits(&t), ("HEVC".into(), Some(8)));
        t.private = hvcc_with_profile(2, 2);
        assert_eq!(video_codec_and_bits(&t), ("HEVC Main 10".into(), Some(10)));
        t.codec = Codec::H264;
        t.private = avcc_with_profile(100);
        assert_eq!(video_codec_and_bits(&t), ("H.264".into(), Some(8)));
        t.private = avcc_with_profile(110);
        assert_eq!(video_codec_and_bits(&t), ("H.264 High 10".into(), Some(10)));

        let pq = Color {
            transfer: Color::TRANSFER_PQ,
            ..Color::default()
        };
        let hlg = Color {
            transfer: Color::TRANSFER_HLG,
            ..Color::default()
        };
        assert_eq!(hdr_label(pq, None, false).as_deref(), Some("HDR10"));
        assert_eq!(hdr_label(pq, None, true).as_deref(), Some("HDR10+"));
        assert_eq!(hdr_label(hlg, None, false).as_deref(), Some("HLG"));
        assert_eq!(hdr_label(Color::default(), None, false), None);
        assert_eq!(
            hdr_label(pq, Some("8.1".into()), true).as_deref(),
            Some("Dolby Vision 8.1")
        );
    }

    #[test]
    fn parses_cropdetect_and_computes_active_aspect_union() {
        let line = "[Parsed_cropdetect_0 @ 0x1] x1:0 x2:3839 y1:276 y2:1883 w:3840 h:1608 x:0 y:276 pts:0 t:0.000000 limit:0.095000 crop=3840:1608:0:276";
        assert_eq!(
            parse_cropdetect(line, 3840, 2160),
            Some((0, 3839, 276, 1883))
        );
        let all_black = "[Parsed_cropdetect_0 @ 0x1] x1:3839 x2:0 y1:2159 y2:0 w:-3838 h:-2158";
        assert_eq!(parse_cropdetect(all_black, 3840, 2160), None);

        // 4K 2.39:1 letterbox: one dark frame crops tighter, union recovers true 1608px height.
        let boxes = [
            (0, 3839, 276, 1883),
            (10, 3829, 320, 1840),
            (0, 3839, 276, 1883),
            (0, 3839, 278, 1881),
        ];
        assert_eq!(active_aspect_from_boxes(&boxes, 3840, 2160), Some(2.39));

        // IMAX mixed frame (one full 16:9 sample) must NOT falsely report letterboxed scope.
        let imax = [
            (0, 3839, 276, 1883),
            (0, 3839, 0, 2159),
            (0, 3839, 276, 1883),
        ];
        assert_eq!(active_aspect_from_boxes(&imax, 3840, 2160), None);

        // Fewer than 3 valid samples rejected.
        assert_eq!(active_aspect_from_boxes(&boxes[..2], 3840, 2160), None);

        // Asymmetric bars rejected.
        let asym = [
            (0, 1919, 140, 1079),
            (0, 1919, 140, 1079),
            (0, 1919, 140, 1079),
        ];
        assert_eq!(active_aspect_from_boxes(&asym, 1920, 1080), None);
    }

    #[test]
    fn imax_and_full_frame_samples_keep_the_container_ratio() {
        let scope = (0, 3839, 276, 1883);
        let dark = (0, 3839, 320, 1840);
        // A scope film: every sample letterboxed; a dark one crops tighter.
        let all_scope = [scope, scope, dark, scope, scope, scope, scope, scope, scope];
        assert_eq!(aspect_verdict(&all_scope, 3840, 2160), Some(2.39));
        // IMAX: some scenes open up to 1.90:1 (70 px bars) or full 16:9.
        let mut imax = all_scope;
        imax[4] = (0, 3839, 70, 2089);
        assert_eq!(aspect_verdict(&imax, 3840, 2160), None);
        imax[4] = (0, 3839, 0, 2159);
        assert_eq!(aspect_verdict(&imax, 3840, 2160), None);
        // A 16:9 film with one dark scene that looks letterboxed: still the container's.
        let mut flat = [(0, 3839, 0, 2159); 9];
        flat[2] = scope;
        assert_eq!(aspect_verdict(&flat, 3840, 2160), None);
        // Too few samples, or all full frame: no ratio.
        assert_eq!(aspect_verdict(&all_scope[..4], 3840, 2160), None);
        assert_eq!(aspect_verdict(&[(0, 3839, 0, 2159); 9], 3840, 2160), None);
        // Samples spread over 12%..88% of the film.
        let ts = aspect_sample_times(1000.0);
        assert_eq!(ts.len(), ASPECT_SAMPLES);
        assert!((ts[0] - 120.0).abs() < 1e-9 && (ts[ASPECT_SAMPLES - 1] - 880.0).abs() < 1e-9);
        assert!(aspect_worth_checking(3840, 2160, 7200.0));
        assert!(!aspect_worth_checking(3840, 1608, 7200.0));
        assert!(!aspect_worth_checking(1280, 720, 30.0));
    }

    #[test]
    fn h264_av1_and_vp9_bit_depths() {
        // An SPS of High 4:2:2 (122): chroma_format_idc 2 (ue "011"), luma depth 10 (ue
        // bit_depth_luma_minus8 = 2: "011").
        // profile 122, flags 0, level 40, then bits: sps_id ue(0)="1", chroma ue(2)="011",
        // luma ue(2)="011", pad.
        let sps = [0x67, 122, 0x00, 40, 0b1011_0110, 0b1000_0000];
        assert_eq!(h264_sps_bit_depth(&sps), Some(10));
        // Main profile (77) can't be anything but 8-bit.
        assert_eq!(h264_sps_bit_depth(&[0x67, 77, 0, 40, 0x80]), Some(8));
        let avcc = |profile: u8, sps: &[u8]| -> Arc<[u8]> {
            let mut b = vec![1u8, profile, 0, 40, 0xFF, 0xE1];
            b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            b.extend_from_slice(sps);
            b.push(0);
            Arc::from(b)
        };
        let mut t = Track {
            id: 0,
            kind: Kind::Video,
            codec: Codec::H264,
            codec_id: "V_MPEG4/ISO/AVC".into(),
            private: avcc(122, &sps),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: None,
        };
        assert_eq!(
            video_codec_and_bits(&t),
            ("H.264 High 4:2:2".into(), Some(10))
        );
        // 4:4:4 without an SPS to read: the profile says 10.
        t.private = avcc_with_profile(244);
        assert_eq!(
            video_codec_and_bits(&t),
            ("H.264 High 4:4:4".into(), Some(10))
        );
        // AV1: high_bitdepth, then twelve_bit.
        t.codec = Codec::Av1;
        t.private = Arc::from([0x81u8, 0x08, 0x40, 0x00]);
        assert_eq!(video_codec_and_bits(&t).1, Some(10));
        t.private = Arc::from([0x81u8, 0x48, 0x60, 0x00]);
        assert_eq!(video_codec_and_bits(&t).1, Some(12));
        t.private = Arc::from([0x81u8, 0x08, 0x00, 0x00]);
        assert_eq!(video_codec_and_bits(&t).1, Some(8));
        // VP9: MP4 vpcC, then Matroska's feature list.
        t.codec = Codec::Vp9;
        t.private = Arc::from([1u8, 0, 0, 0, 2, 31, 0xA2, 0x02, 0x02, 0x02, 0, 0]);
        assert_eq!(video_codec_and_bits(&t).1, Some(10));
        t.private = Arc::from([1u8, 1, 2, 2, 1, 31, 3, 1, 12]);
        assert_eq!(video_codec_and_bits(&t).1, Some(12));
        t.private = Arc::from([]);
        assert_eq!(video_codec_and_bits(&t).1, None);
    }

    #[test]
    fn hdr10_plus_is_found_in_a_t35_message() {
        // HEVC prefix SEI (type 39), payload 4 (T.35), Samsung ST 2094-40.
        let sei = [
            0x00, 0x00, 0x00, 0x10, 0x4E, 0x01, 0x04, 0x40, 0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04,
            0x01, 0x40,
        ];
        assert!(hdr10_plus(&sei));
        // Another T.35 provider (e.g. Dolby's 0x003B) is not HDR10+.
        assert!(!hdr10_plus(&[0xB5, 0x00, 0x3B, 0x00, 0x00, 0x08, 0x00]));
    }

    #[test]
    fn sound_is_told_apart_by_its_first_packet() {
        let t = |codec: Codec, id: &str, ch: u16| audio_track(1, codec, id, "en", "", ch);
        // TrueHD: access unit header, major sync, 4 substreams → Atmos.
        let mut au = vec![0u8; 32];
        au[4..8].copy_from_slice(&[0xF8, 0x72, 0x6F, 0xBA]);
        au[12..14].copy_from_slice(&[0xB7, 0x52]);
        au[20] = 0x30; // three substreams: plain TrueHD
        let thd = t(Codec::TrueHd, "A_TRUEHD", 8);
        assert_eq!(audio_summary(&thd, Some(&au)), "TrueHD 7.1");
        au[20] = 0x40;
        assert_eq!(audio_summary(&thd, Some(&au)), "TrueHD Atmos 7.1");
        au[20] = 0x30;
        au[21] = 0x80;
        assert!(truehd_atmos(&au));

        let dts = |parts: &[[u8; 4]]| -> Vec<u8> {
            let mut f = vec![0x7F, 0xFE, 0x80, 0x01, 0, 0, 0, 0];
            for p in parts {
                f.extend_from_slice(&[9, 9, 9, 9]);
                f.extend_from_slice(p);
            }
            f
        };
        const EXSS: [u8; 4] = [0x64, 0x58, 0x20, 0x25];
        const XLL: [u8; 4] = [0x41, 0xA2, 0x95, 0x47];
        let d6 = t(Codec::Dts, "A_DTS", 6);
        let d8 = t(Codec::Dts, "A_DTS", 8);
        let d7 = t(Codec::Dts, "A_DTS", 7);
        assert_eq!(
            audio_summary(&d8, Some(&dts(&[EXSS, XLL]))),
            "DTS-HD MA 7.1"
        );
        assert_eq!(
            audio_summary(&d8, Some(&dts(&[EXSS, XLL, [0x02, 0x00, 0x08, 0x50]]))),
            "DTS:X 7.1"
        );
        assert_eq!(
            audio_summary(&d6, Some(&dts(&[EXSS, [0x65, 0x5E, 0x31, 0x5E]]))),
            "DTS-HD HRA 5.1"
        );
        // DTS-ES 6.1 (XCh, no DTS-HD substream) is not DTS-HD MA, packet or not.
        assert_eq!(
            audio_summary(&d7, Some(&dts(&[[0x5A, 0x5A, 0x5A, 0x5A]]))),
            "DTS-ES 6.1"
        );
        assert_eq!(audio_summary(&d7, None), "DTS-ES 6.1");
        assert_eq!(audio_summary(&d6, Some(&dts(&[]))), "DTS 5.1");
        // A core-only stream titled "MA" is still plain DTS.
        let titled = audio_track(1, Codec::Dts, "A_DTS", "en", "DTS-HD MA", 6);
        assert_eq!(audio_summary(&titled, Some(&dts(&[]))), "DTS 5.1");
        assert_eq!(audio_summary(&titled, None), "DTS-HD MA 5.1");
        // Not a DTS frame: the container's word counts.
        assert_eq!(dts_kind(&[1, 2, 3, 4]), None);
        assert_eq!(
            audio_summary(&t(Codec::Dts, "dtsl", 6), None),
            "DTS-HD MA 5.1"
        );
    }

    #[test]
    fn probe_file_runs_no_ffmpeg_and_the_worker_finds_the_letterbox() {
        if !crate::playing::audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("mediainfo-ar-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("scope.mkv");
        let ok = std::process::Command::new(crate::playing::audio_decode::ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=1280x720:r=1:d=65,drawbox=x=0:y=92:w=1280:h=536:color=gray:t=fill",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "5",
            ])
            .arg(&file)
            .stdin(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("ffmpeg lacks libx264: skipped");
            return;
        }
        let size = std::fs::metadata(&file).unwrap().len() as i64;
        let info = probe_file(&file, size).expect("probed letterboxed mkv");
        assert_eq!(info.n("w") as i64, 1280);
        assert_eq!(info.n("h") as i64, 720);
        assert_eq!(info.s("vcodec"), "H.264");
        assert_eq!(info.n("vbits") as i64, 8);
        // The scan never looks at pictures: no `ar` from probing.
        assert!(info.get("ar").is_none());
        let dur = info.n("dur");
        assert_eq!(
            detect_active_aspect(&file, 1280, 720, dur, &|| false),
            Aspect::Ratio(2.39)
        );
        assert_eq!(
            detect_active_aspect(&file, 1280, 720, dur, &|| true),
            Aspect::Preempted
        );

        // Background worker: checks movies only, upgrades v7 entries, sets arv so a second
        // pass is a no-op, and never aspect-scans TV episodes.
        let root = dir.join("lib");
        let state = dir.join("state");
        let movie = root.join("Movies/Scope Film (2024)/Scope Film (2024).mkv");
        let episode = root.join("TV Shows/Some Show/Season 01/Some Show - S01E01.mkv");
        std::fs::create_dir_all(movie.parent().unwrap()).unwrap();
        std::fs::create_dir_all(episode.parent().unwrap()).unwrap();
        std::fs::copy(&file, &movie).unwrap();
        std::fs::copy(&file, &episode).unwrap();

        let cat = crate::library::catalog::Catalog::scan(&root, Some(&state));
        // Scan never runs ffmpeg: neither movie nor episode has `ar`.
        let movie_id =
            crate::library::catalog::path_id("Movies/Scope Film (2024)/Scope Film (2024).mkv");
        let ep_id =
            crate::library::catalog::path_id("TV Shows/Some Show/Season 01/Some Show - S01E01.mkv");
        assert!(cat
            .get(&movie_id)
            .unwrap()
            .info
            .as_ref()
            .unwrap()
            .get("ar")
            .is_none());
        assert!(cat
            .get(&ep_id)
            .unwrap()
            .info
            .as_ref()
            .unwrap()
            .get("ar")
            .is_none());

        // Busy: yields immediately with more=true.
        let busy_pass = fill_missing(&state, &cat, &|| true, &|| {});
        assert_eq!(
            busy_pass,
            AspectPass {
                done: 0,
                more: true
            }
        );

        // Idle: detects movie's 2.39 letterbox and ignores the TV episode.
        let updates = std::sync::atomic::AtomicUsize::new(0);
        let pass = fill_missing(&state, &cat, &|| false, &|| {
            updates.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        assert_eq!(
            pass,
            AspectPass {
                done: 1,
                more: false
            }
        );
        assert_eq!(updates.load(std::sync::atomic::Ordering::Relaxed), 1);

        let cat2 = crate::library::catalog::Catalog::scan(&root, Some(&state));
        assert_eq!(
            cat2.get(&movie_id).unwrap().info.as_ref().unwrap().n("ar"),
            2.39
        );
        assert!(cat2
            .get(&ep_id)
            .unwrap()
            .info
            .as_ref()
            .unwrap()
            .get("ar")
            .is_none());

        // Second pass: arv is already AR_VERSION, so zero work is repeated.
        let again = fill_missing(&state, &cat2, &|| false, &|| {});
        assert_eq!(
            again,
            AspectPass {
                done: 0,
                more: false
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
