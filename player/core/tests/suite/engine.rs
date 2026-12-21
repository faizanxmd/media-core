//! Engine integration tests on simulated hardware.

use crate::common::*;
use coreplayer::engine::{Event, Options, Phase, SeekMode};
use coreplayer::sim::SimConfig;
use coreplayer::Us;
use std::time::{Duration, Instant};

#[test]
fn diagnostics_record_a_start_a_seek_and_a_failed_open() {
    let r = start(MKV, Options::default());
    r.wait(5.0, "the first picture", |r| r.first_frame());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(10), SeekMode::Keyframe);
    r.wait(5.0, "the seek's picture", |r| {
        r.p().diagnostics().contains("\"seek_frame\"")
    });
    let j = r.p().diagnostics();
    for want in [
        "\"outcome\":\"playing\"",
        "\"first_frame\"",
        "\"first_audio\"",
        "\"seeks\":1",
        "\"seek\",\"to_ms=10000 ",
    ] {
        assert!(j.contains(want), "{want} missing from {j}");
    }
    assert!(j.contains(&format!("\"attempt\":\"{}\"", r.p().attempt_id())));
    r.p().mark_closed();
    assert!(r.p().diagnostics().contains("\"outcome\":\"closed\""));

    let bad = start("/nonexistent/film.mkv", Options::default());
    bad.wait(5.0, "failure", |r| r.phase() == Some(Phase::Failed));
    let j = bad.p().diagnostics();
    assert!(j.contains("\"outcome\":\"failed_start\""), "{j}");
    assert!(j.contains("\"cause\":\"connection\""), "{j}");
}

#[test]
fn reported_scenarios_replay_without_failing() {
    use coreplayer::engine::diag::{parse_scenario, replay_step};
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/scenarios");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "txt"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    for f in files {
        let steps = parse_scenario(&std::fs::read_to_string(&f).unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", f.display()));
        let r = start(MKV, Options::default());
        let t0 = Instant::now();
        for s in &steps {
            let due = t0 + Duration::from_millis(s.at_ms);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            replay_step(r.p(), s, 20_000);
        }
        r.wait(5.0, "ready after the scenario", |r| {
            r.phase() == Some(Phase::Ready) && r.p().snapshot().playing
        });
        let j = r.p().diagnostics();
        assert!(!j.contains("\"outcome\":\"failed"), "{}: {j}", f.display());
    }
}

#[test]
fn a_failing_video_decoder_is_named_in_diagnostics() {
    let cfg = SimConfig {
        video_errors: (1..=200).collect(),
        ..Default::default()
    };
    let r = start_on(MKV, Options::default(), cfg);
    r.wait(10.0, "failed", |r| r.phase() == Some(Phase::Failed));
    let j = r.p().diagnostics();
    assert!(j.contains("\"cause\":\"video_decoder\""), "{j}");
    assert!(j.contains("\"outcome\":\"failed"), "{j}");
}

#[test]
fn diagnostics_record_track_choices_by_language() {
    let r = start(DUAL, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let opened = r
        .events
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match e {
            Event::Opened(o) => Some(o.clone()),
            _ => None,
        })
        .unwrap();
    let j = r.p().diagnostics();
    assert!(
        j.contains("\"choice_audio\"") && j.contains("|auto\""),
        "{j}"
    );
    let other = opened
        .tracks
        .iter()
        .find(|t| t.kind == coreplayer::media::Kind::Audio && Some(t.id) != opened.audio)
        .unwrap();
    r.p().select_audio(other.id);
    r.wait(5.0, "the picked sound", |r| {
        r.p().diagnostics().contains("|picked\"")
    });
}
