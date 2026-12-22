//! Events to Kotlin as small JSON strings (Kotlin parses them with org.json). Written by hand:
//! a few event shapes don't justify a serialisation framework in the binary.

use coreplayer::engine::{Event, Opened, Phase, Snapshot, TrackInfo};
use coreplayer::media::Kind;
use coreplayer::subtitle::{Body, Cue};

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

/// A float as JSON, which has no NaN or infinity: those become 0.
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

/// (kind code, JSON) for an event other than cues.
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
        // The network is failing under the player (it keeps trying), or came back.
        Event::Network {
            trouble,
            film_late,
            saved_until,
        } => {
            let saved = saved_until.map_or("null".into(), |t| (t.0 / 1000).to_string());
            (
                6,
                format!(
                    "{{\"trouble\":{trouble},\"film_late\":{film_late},\"saved_until_ms\":{saved}}}"
                ),
            )
        }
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

/// Cues as JSON; bitmaps refer by index to the pixel arrays sent alongside.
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
        "{{\"decoder\":{},\"video\":{},\"audio\":{},\"width\":{},\"height\":{},\"shown\":{},\"dropped\":{},\"skipped\":{},\"lateMs\":{},\"driftMs\":{},\"bufferBytes\":{},\"aheadMs\":{},\"rate\":{},\"reconnects\":{},\"startupMs\":{},\"seekMs\":{},\"stalls\":{}}}",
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
        t.video_stalls
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_trouble_reaches_the_app() {
        let (k, j) = event(&Event::Network {
            trouble: true,
            film_late: false,
            saved_until: None,
        })
        .unwrap();
        assert_eq!(
            (k, j.as_str()),
            (
                6,
                "{\"trouble\":true,\"film_late\":false,\"saved_until_ms\":null}"
            )
        );
        let (_, j) = event(&Event::Network {
            trouble: false,
            film_late: true,
            saved_until: Some(coreplayer::Us::from_secs(90)),
        })
        .unwrap();
        assert_eq!(
            j,
            "{\"trouble\":false,\"film_late\":true,\"saved_until_ms\":90000}"
        );
    }

    #[test]
    fn escapes() {
        assert_eq!(esc("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
    }

    #[test]
    fn opened_includes_video_fps_and_null_otherwise() {
        let o = Opened {
            video: Some(0),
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
                    name: String::new(),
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
    }
}
