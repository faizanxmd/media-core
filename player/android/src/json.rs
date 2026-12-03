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

fn kind(k: Kind) -> &'static str {
    match k {
        Kind::Video => "video",
        Kind::Audio => "audio",
        Kind::Subtitle => "text",
    }
}

fn track(t: &TrackInfo) -> String {
    format!(
        "{{\"id\":{},\"kind\":\"{}\",\"lang\":{},\"name\":{},\"codec\":{},\"mime\":{},\"channels\":{},\"width\":{},\"height\":{},\"default\":{},\"forced\":{},\"sdh\":{},\"commentary\":{},\"playable\":{}}}",
        t.id,
        kind(t.kind),
        esc(&t.language),
        esc(&t.name),
        esc(&t.codec),
        esc(t.mime),
        t.channels,
        t.width,
        t.height,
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
        let (k, j) = event(&Event::Network { trouble: true }).unwrap();
        assert_eq!((k, j.as_str()), (6, "{\"trouble\":true}"));
        let (_, j) = event(&Event::Network { trouble: false }).unwrap();
        assert_eq!(j, "{\"trouble\":false}");
    }

    #[test]
    fn escapes() {
        assert_eq!(esc("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
    }
}
