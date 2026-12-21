//! Shared JSON formatting for player events, subtitle cues, and stats used by both the Android
//! JNI binding and the macOS C binding so both apps receive identical schemas.

use super::{Event, Opened, Phase, Snapshot, TrackInfo};
use crate::media::Kind;
use crate::subtitle::{Body, Cue};

/// `s` as a quoted JSON string.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn num(f: f32) -> String {
    if f.is_finite() {
        f.to_string()
    } else {
        "0".into()
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or("null".into(), |x| x.to_string())
}

fn opt_f64(v: Option<f64>) -> String {
    match v {
        Some(f) if f.is_finite() && f > 0.0 => f.to_string(),
        _ => "null".into(),
    }
}

fn kind(k: Kind) -> &'static str {
    match k {
        Kind::Video => "video",
        Kind::Audio => "audio",
        Kind::Subtitle => "text",
    }
}

fn track(t: &TrackInfo) -> String {
    format!(
        "{{\"id\":{},\"kind\":\"{}\",\"lang\":{},\"name\":{},\"codec\":{},\"mime\":{},\"channels\":{},\"width\":{},\"height\":{},\"fps\":{},\"default\":{},\"forced\":{},\"sdh\":{},\"commentary\":{},\"playable\":{}}}",
        t.id,
        kind(t.kind),
        esc(&t.language),
        esc(&t.name),
        esc(&t.codec),
        esc(t.mime),
        t.channels,
        t.width,
        t.height,
        opt_f64(t.fps),
        t.default,
        t.forced,
        t.hearing_impaired,
        t.commentary,
        t.playable
    )
}

fn opened(o: &Opened) -> String {
    let tracks: Vec<String> = o.tracks.iter().map(track).collect();
    let chapters: Vec<String> = o
        .chapters
        .iter()
        .map(|c| format!("{{\"start\":{},\"title\":{}}}", c.start.0, esc(&c.title)))
        .collect();
    format!(
        "{{\"duration\":{},\"video\":{},\"audio\":{},\"text\":{},\"tracks\":[{}],\"chapters\":[{}],\"keyframes\":{}}}",
        opt(o.duration.map(|d| d.0)),
        opt(o.video),
        opt(o.audio),
        opt(o.subtitle),
        tracks.join(","),
        chapters.join(","),
        o.keyframes.len()
    )
}

pub fn phase(p: Phase) -> &'static str {
    match p {
        Phase::Opening => "opening",
        Phase::Buffering => "buffering",
        Phase::Ready => "ready",
        Phase::Ended => "ended",
        Phase::Failed => "failed",
    }
}

/// Numeric phase code shared by FFI snapshots (`0..=4`).
pub fn phase_code(p: Option<Phase>) -> i32 {
    match p {
        Some(Phase::Opening) | None => 0,
        Some(Phase::Buffering) => 1,
        Some(Phase::Ready) => 2,
        Some(Phase::Ended) => 3,
        Some(Phase::Failed) => 4,
    }
}

/// `(kind code, JSON)` for an event other than cues.
pub fn event(e: &Event) -> Option<(i32, String)> {
    Some(match e {
        Event::Opened(o) => (1, opened(o)),
        Event::Phase(p) => (2, format!("{{\"phase\":\"{}\"}}", phase(*p))),
        Event::VideoSize {
            width,
            height,
            aspect,
        } => (
            3,
            format!(
                "{{\"width\":{width},\"height\":{height},\"aspect\":{}}}",
                num(*aspect)
            ),
        ),
        Event::FirstFrame => (4, "{}".into()),
        Event::Network { trouble } => (6, format!("{{\"trouble\":{trouble}}}")),
        Event::Error { kind, message } => (
            7,
            format!("{{\"kind\":{},\"message\":{}}}", esc(kind), esc(message)),
        ),
        Event::TracksChanged { audio, subtitle } => (
            8,
            format!("{{\"audio\":{},\"text\":{}}}", opt(*audio), opt(*subtitle)),
        ),
        Event::Cues(_) => return None,
    })
}

/// Cues as JSON; bitmaps refer by index to the pixel arrays sent alongside, in order.
pub fn cues(c: &[Cue]) -> String {
    let mut bitmap = 0;
    let items: Vec<String> = c
        .iter()
        .map(|c| match &c.body {
            Body::Text { text, top } => format!("{{\"text\":{},\"top\":{}}}", esc(text), top),
            Body::Bitmap(b) => {
                let s = format!(
                    "{{\"bitmap\":{},\"x\":{},\"y\":{},\"w\":{},\"h\":{},\"cw\":{},\"ch\":{}}}",
                    bitmap, b.x, b.y, b.width, b.height, b.canvas_width, b.canvas_height
                );
                bitmap += 1;
                s
            }
        })
        .collect();
    format!("[{}]", items.join(","))
}

pub fn stats(s: &Snapshot) -> String {
    let t = &s.stats;
    format!(
        "{{\"decoder\":{},\"video\":{},\"audio\":{},\"width\":{},\"height\":{},\"shown\":{},\"dropped\":{},\"skipped\":{},\"lateMs\":{},\"driftMs\":{},\"bufferBytes\":{},\"aheadMs\":{},\"rate\":{},\"reconnects\":{},\"startupMs\":{},\"seekMs\":{},\"stalls\":{},\"prewarmed\":{},\"scrubFrames\":{},\"lastScrubMs\":{}}}",
        esc(&t.video_decoder),
        esc(&t.video_codec),
        esc(&t.audio_path),
        t.width,
        t.height,
        t.frames_shown,
        t.frames_dropped,
        t.frames_skipped,
        num(t.avg_lateness_ms),
        num(t.audio_drift_ms),
        t.buffer_bytes,
        t.buffer_ahead_ms,
        t.network_rate,
        t.reconnects,
        t.startup_ms,
        t.last_seek_ms,
        t.video_stalls,
        t.prewarmed,
        t.scrub_frames,
        t.last_scrub_ms
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::Bitmap;
    use crate::Us;

    #[test]
    fn events_cues_and_stats_format_cleanly() {
        assert_eq!(esc("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\u0001\"");
        assert_eq!(
            event(&Event::Network { trouble: true }).unwrap(),
            (6, "{\"trouble\":true}".into())
        );
        assert_eq!(
            event(&Event::VideoSize {
                width: 3840,
                height: 2160,
                aspect: f32::NAN,
            })
            .unwrap(),
            (3, "{\"width\":3840,\"height\":2160,\"aspect\":0}".into())
        );
        assert_eq!(phase_code(None), 0);
        assert_eq!(phase_code(Some(Phase::Failed)), 4);
        assert!(event(&Event::Cues(Vec::new())).is_none());

        let o = Opened {
            duration: Some(Us::from_secs(60)),
            video: Some(0),
            audio: Some(1),
            tracks: vec![
                TrackInfo {
                    id: 0,
                    kind: Kind::Video,
                    language: String::new(),
                    name: String::new(),
                    codec: "HEVC Main 10".into(),
                    mime: "video/hevc",
                    channels: 0,
                    width: 3840,
                    height: 2160,
                    fps: Some(23.976),
                    default: true,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    playable: true,
                },
                TrackInfo {
                    id: 1,
                    kind: Kind::Audio,
                    language: "en".into(),
                    name: "Main".into(),
                    codec: "DD+ 5.1".into(),
                    mime: "audio/eac3",
                    channels: 6,
                    width: 0,
                    height: 0,
                    fps: None,
                    default: true,
                    forced: false,
                    hearing_impaired: false,
                    commentary: false,
                    playable: true,
                },
            ],
            ..Default::default()
        };
        let (k, j) = event(&Event::Opened(o)).unwrap();
        assert_eq!(k, 1);
        assert!(j.contains("\"width\":3840,\"height\":2160,\"fps\":23.976,"));
        assert!(j.contains("\"width\":0,\"height\":0,\"fps\":null,"));
        assert_eq!(opt_f64(Some(f64::NAN)), "null");
        assert_eq!(opt_f64(Some(0.0)), "null");

        let bmp = |x| Cue {
            start: Us::ZERO,
            end: Us::from_secs(1),
            body: Body::Bitmap(
                Bitmap {
                    x,
                    y: 900,
                    width: 2,
                    height: 1,
                    canvas_width: 1920,
                    canvas_height: 1080,
                    argb: vec![0xff00_0000, 0xffff_ffff],
                }
                .into(),
            ),
        };
        let text = Cue {
            start: Us::ZERO,
            end: Us::from_secs(1),
            body: Body::Text {
                text: "<i>Hi</i>".into(),
                top: false,
            },
        };
        assert_eq!(
            cues(&[bmp(10), text, bmp(20)]),
            "[{\"bitmap\":0,\"x\":10,\"y\":900,\"w\":2,\"h\":1,\"cw\":1920,\"ch\":1080},{\"text\":\"<i>Hi</i>\",\"top\":false},{\"bitmap\":1,\"x\":20,\"y\":900,\"w\":2,\"h\":1,\"cw\":1920,\"ch\":1080}]"
        );
        let st = stats(&Snapshot::default());
        assert!(st.starts_with("{\"decoder\":\"\""));
        assert!(st.ends_with("\"lastScrubMs\":0}"));
    }
}
