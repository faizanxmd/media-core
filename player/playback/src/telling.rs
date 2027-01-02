//! What the player tells its app, as text: every event, the subtitles on screen and the live
//! numbers. Kotlin and Swift read the same fields.

use crate::player::{Event, Opened, Snapshot, TrackInfo};
use crate::subtitles::{Body, Cue};
use shared::json::Value;
use shared::media::Kind;

fn object(members: Vec<(&str, Value)>) -> Value {
    let named = members.into_iter().map(|(k, v)| (k.to_string(), v));
    Value::Obj(named.collect())
}

/// What happened, by number (`CORE_EVENT_*` in `coreplayer_macos.h`, `EV_*` in Kotlin), and
/// the rest of it. None for subtitles, which go with their pictures (`cues`).
pub fn event(e: &Event) -> Option<(i32, String)> {
    let (what, rest) = match e {
        Event::Opened(o) => (1, opened(o)),
        Event::Phase(p) => (2, vec![("phase", p.name().into())]),
        Event::VideoSize {
            width,
            height,
            aspect,
        } => (
            3,
            vec![
                ("width", (*width).into()),
                ("height", (*height).into()),
                ("aspect", (*aspect).into()),
            ],
        ),
        Event::FirstFrame => (4, Vec::new()),
        Event::Network {
            trouble,
            film_late,
            too_heavy,
            saved_until,
        } => (
            6,
            vec![
                ("trouble", (*trouble).into()),
                ("film_late", (*film_late).into()),
                ("too_heavy", (*too_heavy).into()),
                ("saved_until_ms", saved_until.map(|t| t.ms()).into()),
            ],
        ),
        Event::Error { kind, message } => (
            7,
            vec![
                ("kind", (*kind).into()),
                ("message", message.as_str().into()),
            ],
        ),
        Event::TracksChanged { audio, subtitle } => (
            8,
            vec![("audio", (*audio).into()), ("text", (*subtitle).into())],
        ),
        Event::Cues(_) => return None,
    };
    Some((what, object(rest).to_json()))
}

fn opened(o: &Opened) -> Vec<(&'static str, Value)> {
    let chapter = |c: &shared::media::Chapter| {
        object(vec![
            ("start", c.start.0.into()),
            ("title", c.title.as_str().into()),
        ])
    };
    vec![
        ("duration", o.duration.map(|d| d.0).into()),
        ("video", o.video.into()),
        ("audio", o.audio.into()),
        ("text", o.subtitle.into()),
        ("tracks", Value::Arr(o.tracks.iter().map(track).collect())),
        (
            "chapters",
            Value::Arr(o.chapters.iter().map(chapter).collect()),
        ),
        ("keyframes", o.keyframes.len().into()),
    ]
}

fn track(t: &TrackInfo) -> Value {
    let kind = match t.kind {
        Kind::Video => "video",
        Kind::Audio => "audio",
        Kind::Subtitle => "text",
    };
    let fps = t.fps.filter(|f| f.is_finite() && *f > 0.0);
    object(vec![
        ("id", t.id.into()),
        ("kind", kind.into()),
        ("lang", t.language.as_str().into()),
        ("name", t.name.as_str().into()),
        ("codec", t.codec.as_str().into()),
        ("mime", t.mime.into()),
        ("channels", t.channels.into()),
        ("width", t.width.into()),
        ("height", t.height.into()),
        ("fps", fps.into()),
        ("default", t.default.into()),
        ("forced", t.forced.into()),
        ("sdh", t.hearing_impaired.into()),
        ("commentary", t.commentary.into()),
        ("playable", t.playable.into()),
    ])
}

/// The subtitles on screen. Those that are pictures name theirs by its place among the
/// pictures sent alongside.
pub fn cues(cues: &[Cue]) -> String {
    let mut pictures = 0..;
    let cue = |c: &Cue| match &c.body {
        Body::Text { text, top } => {
            object(vec![("text", text.as_str().into()), ("top", (*top).into())])
        }
        Body::Bitmap(b) => object(vec![
            ("bitmap", pictures.next().into()),
            ("x", b.x.into()),
            ("y", b.y.into()),
            ("w", b.width.into()),
            ("h", b.height.into()),
            ("cw", b.canvas_width.into()),
            ("ch", b.canvas_height.into()),
        ]),
    };
    Value::Arr(cues.iter().map(cue).collect::<Vec<Value>>()).to_json()
}

pub fn stats(s: &Snapshot) -> String {
    let t = &s.stats;
    let numbers = object(vec![
        ("decoder", t.video_decoder.as_str().into()),
        ("video", t.video_codec.as_str().into()),
        ("audio", t.audio_path.as_str().into()),
        ("width", t.width.into()),
        ("height", t.height.into()),
        ("shown", t.frames_shown.into()),
        ("dropped", t.frames_dropped.into()),
        ("skipped", t.frames_skipped.into()),
        ("lateMs", t.avg_lateness_ms.into()),
        ("driftMs", t.audio_drift_ms.into()),
        ("bufferBytes", t.buffer_bytes.into()),
        ("aheadMs", t.buffer_ahead_ms.into()),
        ("rate", t.network_rate.into()),
        ("reconnects", t.reconnects.into()),
        ("startupMs", t.startup_ms.into()),
        ("seekMs", t.last_seek_ms.into()),
        ("stalls", t.video_stalls.into()),
        ("headStarted", t.head_started.into()),
        ("scrubFrames", t.scrub_frames.into()),
        ("lastScrubMs", t.last_scrub_ms.into()),
    ]);
    numbers.to_json()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitles::Bitmap;
    use shared::Us;

    /// The apps look these names up: a renamed one is silently lost there.
    #[test]
    fn the_apps_find_what_they_look_for() {
        let sound = TrackInfo {
            id: 1,
            kind: Kind::Audio,
            language: "en".into(),
            name: "Main \"mix\"".into(),
            codec: "PCM 7.1".into(),
            mime: "audio/raw",
            channels: 8,
            width: 0,
            height: 0,
            fps: Some(f64::NAN),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            playable: true,
        };
        let opened = Event::Opened(Opened {
            duration: Some(Us::from_secs(60)),
            tracks: vec![sound],
            audio: Some(1),
            ..Opened::default()
        });
        let trouble = Event::Network {
            trouble: false,
            film_late: true,
            too_heavy: false,
            saved_until: Some(Us::from_secs(90)),
        };
        let changed = Event::TracksChanged {
            audio: Some(2),
            subtitle: None,
        };
        for (e, want) in [
            (
                opened,
                (
                    1,
                    r#"{"duration":60000000,"video":null,"audio":1,"text":null,"tracks":[{"id":1,"kind":"audio","lang":"en","name":"Main \"mix\"","codec":"PCM 7.1","mime":"audio/raw","channels":8,"width":0,"height":0,"fps":null,"default":true,"forced":false,"sdh":false,"commentary":false,"playable":true}],"chapters":[],"keyframes":0}"#,
                ),
            ),
            (
                trouble,
                (
                    6,
                    r#"{"trouble":false,"film_late":true,"too_heavy":false,"saved_until_ms":90000}"#,
                ),
            ),
            (changed, (8, r#"{"audio":2,"text":null}"#)),
        ] {
            assert_eq!(event(&e), Some((want.0, want.1.to_string())));
        }
    }

    #[test]
    fn subtitles_number_their_pictures() {
        let cue = |body| Cue {
            start: Us::ZERO,
            end: Us::from_secs(1),
            body,
        };
        let picture = |x| {
            let b = Bitmap {
                x,
                y: 900,
                width: 2,
                height: 1,
                canvas_width: 1920,
                canvas_height: 1080,
                argb: vec![0xff00_0000, 0xffff_ffff],
            };
            cue(Body::Bitmap(b.into()))
        };
        let text = cue(Body::Text {
            text: "Hi".into(),
            top: false,
        });
        assert_eq!(
            cues(&[picture(10), text, picture(20)]),
            r#"[{"bitmap":0,"x":10,"y":900,"w":2,"h":1,"cw":1920,"ch":1080},{"text":"Hi","top":false},{"bitmap":1,"x":20,"y":900,"w":2,"h":1,"cw":1920,"ch":1080}]"#
        );
    }
}
