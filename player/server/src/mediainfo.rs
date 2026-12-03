//! Picture, sound and chapter details read straight from the file via `coreplayer`
//! (no `ffprobe` needed). Produces the same `MInfo` JSON shape as `engine/mediainfo.go`
//! and caches entries in `<state>/mediainfo.json` keyed by path, size and mtime.

use crate::json::Value;
use coreplayer::container;
use coreplayer::io::FileSource;
use coreplayer::media::{Codec, Color, Kind, MediaInfo, Track};
use std::path::Path;
use std::sync::Arc;

/// Matches `miVersion` in `engine/mediainfo.go`.
pub const MI_VERSION: i64 = 7;

/// Probes a video file using `coreplayer`'s container parser and returns an `MInfo` JSON object.
/// Returns `None` if the file isn't a recognised container or can't be opened.
pub fn probe_file(path: &Path, size: i64) -> Option<Value> {
    let src = Arc::new(FileSource::open(path.to_str()?).ok()?);
    let demux = container::open(src).ok()?;
    Some(from_media_info(demux.info(), path, size))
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
        let vc = vt.codec.label();
        if !vc.is_empty() {
            out.push("vcodec", vc);
        }
    }

    if !audios.is_empty() {
        let tracks: Vec<Value> = audios
            .iter()
            .map(|t| {
                let s = audio_summary(t);
                if t.language.is_empty() {
                    Value::from(s)
                } else {
                    Value::from(format!("{} ({})", s, t.language.to_uppercase()))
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
            let l = if s.language.is_empty() {
                "und".to_string()
            } else {
                s.language.clone()
            };
            if !langs.contains(&l) {
                langs.push(l);
            }
        }
        out.push(
            "subs",
            Value::Arr(langs.into_iter().map(Value::from).collect()),
        );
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

fn audio_summary(t: &Track) -> String {
    let base = t.codec.label();
    let ch = t.audio.as_ref().map_or(0, |a| a.channels);
    let ch_label = match ch {
        0 => "",
        1 => "1.0",
        2 => "2.0",
        6 => "5.1",
        8 => "7.1",
        _ => "",
    };
    if ch_label.is_empty() {
        base
    } else {
        format!("{base} {ch_label}")
    }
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
                    private: Arc::from([]),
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
                Track {
                    id: 1,
                    kind: Kind::Audio,
                    codec: Codec::Dts,
                    codec_id: "A_DTS".into(),
                    private: Arc::from([]),
                    language: "en".into(),
                    name: "DTS-HD MA".into(),
                    default: true,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    video: None,
                    audio: Some(AudioParams {
                        sample_rate: 48_000,
                        channels: 6,
                        bits: 24,
                    }),
                },
                Track {
                    id: 2,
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
            ],
        };
        let v = from_media_info(&mi, Path::new("/srv/Movies/Sample.mkv"), 18_000_000_000);
        assert_eq!(v.s("res"), "4K");
        assert_eq!(v.s("hdr"), "Dolby Vision 8.1");
        assert_eq!(v.s("vcodec"), "HEVC");
        assert_eq!(v.s("audio"), "DTS 5.1");
        assert_eq!(v.s("acodec"), "dts");
        assert_eq!(v.s("container"), "mkv");
        assert_eq!(v.get("pgs").and_then(Value::bool), Some(true));
        assert_eq!(v.n("w") as i64, 3840);
        assert_eq!(v.n("h") as i64, 2160);
        assert_eq!(v.n("mbps"), 20.0);
        assert_eq!(v.get("chapters").unwrap().arr().len(), 1);
    }
}
