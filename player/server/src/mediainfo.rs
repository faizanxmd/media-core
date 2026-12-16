//! Picture, sound and chapter details read straight from the file via `coreplayer`
//! (no `ffprobe` needed). Produces the same `MInfo` JSON shape as `engine/mediainfo.go`
//! and caches entries in `<state>/mediainfo.json` keyed by path, size and mtime.

use crate::json::Value;
use coreplayer::codec::{audio, nal};
use coreplayer::container;
use coreplayer::io::FileSource;
use coreplayer::media::{Codec, Color, Kind, MediaInfo, Track};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

/// Matches `miVersion` in `engine/mediainfo.go` (bumped to 8 for 10-bit/HDR/Atmos/full-lang/active-AR).
pub const MI_VERSION: i64 = 8;

/// Probes a video file using `coreplayer`'s container parser and returns an `MInfo` JSON object.
/// Returns `None` if the file isn't a recognised container or can't be opened.
pub fn probe_file(path: &Path, size: i64) -> Option<Value> {
    let src = Arc::new(FileSource::open(path.to_str()?).ok()?);
    let demux = container::open(src).ok()?;
    let info = demux.info();
    let mut out = from_media_info(info, path, size);
    if let Some(ar) = detect_active_aspect(path, info) {
        out.push("ar", ar);
    }
    Some(out)
}

/// Converts a parsed `coreplayer::media::MediaInfo` into the `MInfo` JSON object the apps expect.
pub fn from_media_info(info: &MediaInfo, path: &Path, size: i64) -> Value {
    let mut out = Value::obj();

    let video = info.of_kind(Kind::Video).next();
    let audios: Vec<&Track> = info.of_kind(Kind::Audio).collect();
    let subs: Vec<&Track> = info.of_kind(Kind::Subtitle).collect();

    if let Some(vt) = video {
        if let Some(vp) = &vt.video {
            let res = resolution_label(vp.width, vp.height);
            if !res.is_empty() {
                out.push("res", res);
            }
            if let Some(hdr) = hdr_label(vp.color, vp.dovi.as_ref().map(|d| d.label())) {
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
        let label = audio_summary(def_audio);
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
                let s = audio_summary(t);
                let lang = crate::names::lang_name(&t.language);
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
            let name = crate::names::lang_name(&s.language);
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

fn hdr_label(color: Color, dovi_label: Option<String>) -> Option<String> {
    if let Some(dv) = dovi_label {
        return Some(format!("Dolby Vision {dv}"));
    }
    match color.transfer {
        Color::TRANSFER_PQ => Some("HDR10".into()),
        Color::TRANSFER_HLG => Some("HLG".into()),
        _ => None,
    }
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
                if avc.profile == 110 {
                    ("H.264 High 10".into(), Some(10))
                } else {
                    ("H.264".into(), Some(8))
                }
            } else {
                ("H.264".into(), None)
            }
        }
        _ => (vt.codec.label(), None),
    }
}

fn has_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == word)
}

fn audio_summary(t: &Track) -> String {
    let lower = t.name.to_ascii_lowercase();
    let atmos = lower.contains("atmos");
    let base = match &t.codec {
        Codec::TrueHd if atmos => "TrueHD Atmos".into(),
        Codec::Eac3 if atmos => "DD+ Atmos".into(),
        Codec::Dts => {
            if t.codec_id.eq_ignore_ascii_case("dtsx")
                || lower.contains("dts:x")
                || lower.contains("dts-x")
            {
                "DTS:X".into()
            } else if lower.contains("dts-hd")
                || lower.contains("master audio")
                || has_word(&lower, "ma")
                || audio::dts_hd(t)
            {
                "DTS-HD MA".into()
            } else {
                "DTS".into()
            }
        }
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

/// Detects the active (non-letterboxed) aspect ratio of a 16:9 HD/4K movie by sampling
/// 5 single keyframes via `ffmpeg cropdetect` and taking the bounding-box union.
fn detect_active_aspect(path: &Path, info: &MediaInfo) -> Option<f64> {
    if !crate::audio_decode::available() {
        return None;
    }
    let vp = info.of_kind(Kind::Video).next()?.video.as_ref()?;
    let (w, h) = (vp.width, vp.height);
    if w < 1280 || h < 720 {
        return None;
    }
    let coded = w as f64 / h as f64;
    if !(1.65..=1.85).contains(&coded) {
        return None;
    }
    let dur = info.duration?.secs_f64();
    if dur < 60.0 {
        return None;
    }

    let mut boxes = Vec::with_capacity(5);
    for frac in [0.15, 0.30, 0.50, 0.70, 0.85] {
        let t = dur * frac;
        let out = crate::thumbs::polite_ffmpeg()
            .args([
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
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .ok();
        let Some(out) = out else { continue };
        if !out.status.success() {
            continue;
        }
        let log = String::from_utf8_lossy(&out.stderr);
        if let Some(b) = parse_cropdetect(&log, w, h) {
            boxes.push(b);
        }
    }
    active_aspect_from_boxes(&boxes, w, h)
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

/// Computes the letterboxed active aspect ratio from the bounding-box union of valid
/// `cropdetect` samples (requiring at least 3 samples and symmetric top/bottom bars).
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
    use coreplayer::media::{AudioParams, Chapter, Dovi, VideoParams};
    use coreplayer::Us;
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
        assert_eq!(hdr_label(pq, None).as_deref(), Some("HDR10"));
        assert_eq!(hdr_label(hlg, None).as_deref(), Some("HLG"));
        assert_eq!(hdr_label(Color::default(), None), None);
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
    fn probe_file_detects_letterboxed_active_aspect_ratio() {
        if !crate::audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("mediainfo-ar-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("scope.mkv");
        let ok = std::process::Command::new(crate::audio_decode::ffmpeg())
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
            .stdin(Stdio::null())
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
        assert_eq!(info.n("ar"), 2.39);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
