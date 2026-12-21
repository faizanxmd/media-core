//! Engine integration tests on simulated hardware.

use crate::common::*;
use coreplayer::engine::{Event, Options, Phase, SeekMode};
use coreplayer::sim::SimConfig;
use coreplayer::Us;
use std::time::{Duration, Instant};

#[test]
fn exact_seek_lands_on_target() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let to = Us::from_ms(9_500); // mid-GOP: frames from 8 s must be decoded and skipped
    let before = r.world.lock().unwrap().shown.len();
    r.p().seek(to, SeekMode::Exact);
    r.wait(5.0, "frames after the target", |r| r.shown_from(to) >= 12);
    let first = r.world.lock().unwrap().shown[before..]
        .iter()
        .map(|s| s.0)
        .find(|p| *p > Us::from_secs(5));
    assert!(
        first.is_some_and(|p| p >= to - Us::from_ms(42)),
        "first frame after the seek {first:?}"
    );
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn exact_seek_past_the_end_ends() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(30), SeekMode::Exact);
    r.wait(5.0, "ended", |r| r.phase() == Some(Phase::Ended));
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
fn plays_to_the_end() {
    let mut r = start(
        MKV,
        Options {
            start_at: Us::from_secs(18),
            ..Default::default()
        },
    );
    r.wait(6.0, "ended", |r| r.phase() == Some(Phase::Ended));
    assert!(r.shown_from(Us::from_ms(19_800)) >= 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn decoder_frozen_by_a_seek_is_restarted() {
    let cfg = SimConfig {
        freeze_after_flush: vec![2], // flush 1 is the start, flush 2 the seek
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(12), SeekMode::Exact);
    r.wait(6.0, "frames after the frozen seek", |r| {
        r.shown_from(Us::from_secs(12)) >= 12
    });
    assert_eq!(r.p().snapshot().stats.video_stalls, 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn a_hole_in_the_sound_keeps_sync() {
    let mut r = start(
        GAP,
        Options {
            start_at: Us::from_secs(2),
            ..Default::default()
        },
    );
    r.wait(10.0, "past the hole", |r| {
        r.p().snapshot().position > Us::from_ms(7_500)
    });
    let w = r.world.lock().unwrap();
    let before = worst_sync(&w, Us::from_ms(2_500), Us::from_ms(3_800)).unwrap();
    let after = worst_sync(&w, Us::from_ms(5_800), Us::from_ms(7_500)).unwrap();
    drop(w);
    assert!(before < Us::from_ms(20), "before the hole: {before}");
    assert!(after < Us::from_ms(20), "after the hole: {after}");
    r.close();
}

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
