//! Agent evals: canned playback reports and what an agent reading `core-engine diag` must
//! (and must not) conclude from them. Cheap and deterministic: `scripts/agent-evals.sh`.

use server::journal::plays::Plays;
use server::journal::telling::{scenario, summary};
use server::json::parse;

struct Case {
    name: &'static str,
    report: &'static str,
    /// Substrings the one-line summary must hold.
    says: &'static [&'static str],
}

const CASES: &[Case] = &[
    Case {
        name: "a read that failed is a connection failure, not Wi-Fi",
        report: r#"{"outcome":"failed_start","cause":"connection","error":"io: read failed: reset","first_frame_ms":null}"#,
        says: &["failed_start", "cause=connection"],
    },
    Case {
        name: "an unexplained failure stays unknown",
        report: r#"{"outcome":"failed","cause":"unknown","error":"eof: end of stream","first_frame_ms":900,"position_ms":61000}"#,
        says: &["failed", "cause=unknown", "playhead=61s"],
    },
    Case {
        name: "a decoder problem is the device's",
        report: r#"{"outcome":"failed","cause":"device","error":"platform: decoder c2.x died","first_frame_ms":700}"#,
        says: &["cause=device"],
    },
    Case {
        name: "a failing audio output is named, not blamed on the network",
        report: r#"{"outcome":"failed","cause":"audio_output","error":"platform: write failed","first_frame_ms":800}"#,
        says: &["cause=audio_output"],
    },
    Case {
        name: "a healthy play shows start time, stalls and where the viewer is",
        report: r#"{"outcome":"playing","first_frame_ms":1500,"stalls":2,"seeks":1,"position_ms":1200000}"#,
        says: &[
            "playing",
            "start=1.5s",
            "stalls=2",
            "seeks=1",
            "playhead=1200s",
        ],
    },
];

#[test]
fn evals_diagnostics_read_correctly() {
    for (i, c) in CASES.iter().enumerate() {
        let d = Plays::default();
        let body = format!(
            r#"{{"attempt":"evalcase{i:08}","platform":"tv","app_version":"1","path":"x","report":{}}}"#,
            c.report
        );
        d.heard(None, &parse(&body).unwrap()).unwrap();
        let v = d.to_json();
        let text = summary(&v);
        for want in c.says {
            assert!(
                text.contains(want),
                "{}: {want:?} missing from {text}",
                c.name
            );
        }
        let lower = text.to_lowercase();
        for never in ["wifi", "wi-fi", "watched"] {
            assert!(!lower.contains(never), "{}: says {never:?}: {text}", c.name);
        }
        assert!(
            scenario(&v, &format!("evalcase{i:08}")).is_some(),
            "{}",
            c.name
        );
    }
}
