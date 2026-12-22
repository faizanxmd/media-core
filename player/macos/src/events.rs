//! Events to the app as small JSON strings (Swift decodes them with `JSONSerialization`).
//! The shapes match the Android binding's, so both apps read the same fields.

use coreplayer::engine::{Event, Opened, Phase, Snapshot, TrackInfo};
use coreplayer::media::Kind;
use coreplayer::subtitle::{Body, Cue};

/// `s` as a JSON string, quoted.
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

/// `CORE_PHASE_*`.
pub fn phase_code(p: Option<Phase>) -> i32 {
    match p {
        Some(Phase::Opening) | None => 0,
        Some(Phase::Buffering) => 1,
        Some(Phase::Ready) => 2,
        Some(Phase::Ended) => 3,
        Some(Phase::Failed) => 4,
    }
}

/// (`CORE_EVENT_*`, JSON) for an event other than cues.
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

/// Cues as JSON; bitmaps refer by index to the pictures sent alongside, in order.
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
    use coreplayer::subtitle::Bitmap;
    use coreplayer::Us;

    #[test]
    fn escapes() {
        assert_eq!(esc("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\u0001\"");
    }

    #[test]
    fn simple_events() {
        assert_eq!(
            event(&Event::Phase(Phase::Ready)).unwrap(),
            (2, "{\"phase\":\"ready\"}".into())
        );
        let (k, j) = event(&Event::Error {
            kind: "io",
            message: "gone \"away\"".into(),
        })
        .unwrap();
        assert_eq!(k, 7);
        assert_eq!(j, "{\"kind\":\"io\",\"message\":\"gone \\\"away\\\"\"}");
        let (_, j) = event(&Event::VideoSize {
            width: 3840,
            height: 2160,
            aspect: f32::NAN,
        })
        .unwrap();
        assert_eq!(j, "{\"width\":3840,\"height\":2160,\"aspect\":0}");
        let (_, j) = event(&Event::TracksChanged {
            audio: Some(2),
            subtitle: None,
        })
        .unwrap();
        assert_eq!(j, "{\"audio\":2,\"text\":null}");
        assert!(event(&Event::Cues(Vec::new())).is_none());
        assert_eq!(phase_code(None), 0);
        assert_eq!(phase_code(Some(Phase::Failed)), 4);
    }

    #[test]
    fn opened_lists_tracks() {
        let o = Opened {
            duration: Some(Us::from_secs(60)),
            tracks: vec![TrackInfo {
                id: 1,
                kind: Kind::Audio,
                language: "en".into(),
                name: "Main".into(),
                codec: "PCM 7.1".into(),
                mime: "audio/raw",
                channels: 8,
                width: 0,
                height: 0,
                fps: None,
                default: true,
                forced: false,
                hearing_impaired: false,
                commentary: false,
                playable: true,
            }],
            audio: Some(1),
            ..Default::default()
        };
        let (k, j) = event(&Event::Opened(o)).unwrap();
        assert_eq!(k, 1);
        assert!(j.starts_with("{\"duration\":60000000,\"video\":null,\"audio\":1,"));
        assert!(j.contains("\"kind\":\"audio\",\"lang\":\"en\""));
        assert!(j.contains("\"channels\":8"));
    }

    #[test]
    fn cues_number_their_bitmaps() {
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
        let j = cues(&[bmp(10), text, bmp(20)]);
        assert_eq!(
            j,
            "[{\"bitmap\":0,\"x\":10,\"y\":900,\"w\":2,\"h\":1,\"cw\":1920,\"ch\":1080},{\"text\":\"<i>Hi</i>\",\"top\":false},{\"bitmap\":1,\"x\":20,\"y\":900,\"w\":2,\"h\":1,\"cw\":1920,\"ch\":1080}]"
        );
    }

    #[test]
    fn stats_are_json() {
        let j = stats(&Snapshot::default());
        assert!(j.starts_with("{\"decoder\":\"\""));
        assert!(j.ends_with("\"lastScrubMs\":0}"));
    }
}
