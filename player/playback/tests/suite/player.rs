//! The whole player on simulated hardware, against a tiny generated clip
//! (20 s, 96x64 H.264 with B-frames, 2 s GOPs, AC-3 stereo; `shared/tests/data`).

use crate::common;

use common::*;
use playback::player::{Event, Options, Phase, SeekMode};
use playback::sim::SimConfig;
use shared::Us;
use std::time::{Duration, Instant};

fn plays(uri: &str) {
    let mut r = start(uri, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "a second of frames", |r| r.shown_from(Us::ZERO) >= 24);
    let s = r.p().snapshot();
    assert!(s.playing);
    assert!(s.position > Us::from_ms(500), "position {}", s.position);
    assert_eq!(s.duration.map(|d| d.0 / 100_000), Some(200));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn plays_mkv() {
    plays(MKV);
}

#[test]
#[ignore = "slow soak"]
fn plays_mp4() {
    plays(MP4);
}

#[test]
#[ignore = "slow soak"]
fn close_during_open_is_quick() {
    let mut r = start(MKV, Options::default());
    assert!(r.close() < Duration::from_millis(500));
}

#[test]
#[ignore = "slow soak"]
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
#[ignore = "slow soak"]
fn exact_seek_past_the_end_ends() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(30), SeekMode::Exact);
    r.wait(5.0, "ended", |r| r.phase() == Some(Phase::Ended));
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn exact_seek_into_the_last_frame_ends() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_ms(19_990), SeekMode::Exact);
    r.wait(5.0, "ended", |r| r.phase() == Some(Phase::Ended));
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn rapid_skips_settle() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    // Five 10-second-style skips, as fast as a remote repeats, all inside the buffer.
    for i in 1..=5 {
        r.p().seek(Us::from_ms(2_000 + i * 2_000), SeekMode::Exact);
        std::thread::sleep(Duration::from_millis(60));
    }
    let to = Us::from_secs(12);
    let t = Instant::now();
    r.wait(4.0, "frames after the last skip", |r| {
        r.shown_from(to) >= 12
    });
    assert!(
        t.elapsed() < Duration::from_millis(1500),
        "settled after {:?}",
        t.elapsed()
    );
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn skips_back_into_history() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(10), SeekMode::Exact);
    r.wait(5.0, "frames after 10 s", |r| {
        r.shown_from(Us::from_secs(10)) >= 12
    });
    r.p().seek(Us::from_secs(4), SeekMode::Exact);
    r.wait(5.0, "frames back at 4 s", |r| {
        let w = r.world.lock().unwrap();
        let last = w.shown.last().map(|s| s.0).unwrap_or(Us::ZERO);
        last >= Us::from_ms(4_300) && last < Us::from_secs(10)
    });
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn pause_and_play() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().pause();
    r.wait(2.0, "paused", |r| !r.p().snapshot().playing);
    std::thread::sleep(Duration::from_millis(150));
    let at = r.p().snapshot().position;
    std::thread::sleep(Duration::from_millis(400));
    let still = r.p().snapshot().position;
    assert!((still - at).0.abs() < 50_000, "{at} → {still}");
    r.p().play();
    r.p().play(); // a repeat is harmless
    r.wait(2.0, "moving again", |r| {
        r.p().snapshot().position > still + Us::from_ms(300)
    });
    r.close();
}

#[test]
#[ignore = "slow soak"]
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
#[ignore = "slow soak"]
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
#[ignore = "slow soak"]
fn decoder_that_keeps_freezing_fails() {
    // Every decoder made freezes after a second of pictures, and a flush doesn't help.
    let cfg = SimConfig {
        freeze_after_frames: Some((24, 100)),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(20.0, "failed", |r| r.phase() == Some(Phase::Failed));
    // A flush first, then new decoders, then the end.
    assert_eq!(r.world.lock().unwrap().video_decoders, 3);
    assert!(r.errors().iter().any(|e| e.starts_with("platform")));
    assert!(r.close() < Duration::from_secs(1));
}

/// Text of the last cues event.
fn last_cues(r: &Run) -> Option<String> {
    r.events.lock().unwrap().iter().rev().find_map(|e| match e {
        Event::Cues(c) => Some(
            c.iter()
                .filter_map(|c| match &c.body {
                    playback::subtitles::Body::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("|"),
        ),
        _ => None,
    })
}

#[test]
#[ignore = "slow soak"]
fn switching_subtitles_is_instant() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "past 3 s", |r| {
        r.p().snapshot().position > Us::from_ms(3_300)
    });
    let flushes = r.world.lock().unwrap().decoder_flushes;
    let t = Instant::now();
    r.p().select_subtitle(Some(3)); // French: "ligne N", N changes every 2 s
    r.wait(2.0, "the French line on screen now", |r| {
        last_cues(r).is_some_and(|c| c.starts_with("ligne"))
    });
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "took {:?}",
        t.elapsed()
    );
    let n = r.p().snapshot().position.0 / 2_000_000;
    let shown = last_cues(&r).unwrap();
    assert!(
        shown == format!("ligne {n}") || shown == format!("ligne {}", n - 1),
        "{shown} at {}",
        r.p().snapshot().position
    );
    // The picture and sound carried on untouched.
    assert_eq!(r.world.lock().unwrap().decoder_flushes, flushes);
    r.p().select_subtitle(None);
    r.wait(1.0, "subtitles off", |r| {
        last_cues(r).as_deref() == Some("")
    });
    r.close();
}

#[test]
#[ignore = "slow soak"]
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
fn unevenly_stamped_sound_leaves_the_picture_smooth() {
    let mut r = start(UNEVEN, Options::default());
    r.wait(10.0, "past three uneven stretches", |r| {
        r.p().snapshot().position > Us::from_ms(5_600)
    });
    let w = r.world.lock().unwrap();
    // How far each picture's time on screen is from what the one before it promised.
    let worst = w
        .shown
        .windows(2)
        .filter(|s| s[0].0 > Us::from_ms(300))
        .map(|s| ((s[1].1 - s[0].1) / 1000 - (s[1].0 - s[0].0).0).abs())
        .max()
        .unwrap();
    drop(w);
    assert!(worst < 25_000, "a picture was {worst} us off its beat");
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_skip_forward_inside_a_long_gop_moves_forward() {
    let mut r = start(LONG_GOP, Options::default());
    r.wait(5.0, "playing a while", |r| {
        r.p().snapshot().position > Us::from_ms(1_000)
    });
    let at = r.p().snapshot().position;
    // The keyframe before at + 10 s is the one at 0: a plain keyframe seek would go back.
    r.p().seek(at + Us::from_secs(10), SeekMode::Keyframe);
    r.wait(5.0, "ready again", |r| {
        r.phase() == Some(Phase::Ready) && r.p().snapshot().position > at + Us::from_secs(9)
    });
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_seek_past_the_last_picture_ends() {
    // The sound runs 2 s past the picture: an exact seek there finds no frame to stop on.
    let mut r = start(LONG_GOP, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_ms(19_000), SeekMode::Exact);
    r.wait(5.0, "ended", |r| r.phase() == Some(Phase::Ended));
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn refused_passthrough_decodes_instead() {
    let cfg = SimConfig {
        refuse_passthrough: true,
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "sound", |r| r.world.lock().unwrap().heard.len() > 20);
    let s = r.p().snapshot();
    assert_eq!(s.phase, Some(Phase::Ready));
    assert!(!s.stats.audio_path.contains("TV"), "{}", s.stats.audio_path);
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn resuming_after_a_pause_keeps_the_time() {
    let cfg = SimConfig {
        stale_report_after_pause: true,
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "playing a while", |r| {
        r.p().snapshot().position > Us::from_ms(1_000)
    });
    r.p().pause();
    r.wait(2.0, "paused", |r| !r.p().snapshot().playing);
    let at = r.p().snapshot().position;
    std::thread::sleep(Duration::from_millis(1_500));
    r.p().play();
    std::thread::sleep(Duration::from_millis(200));
    // Taken at its word, the repeated report would put the clock 1.5 s ahead.
    let now = r.p().snapshot().position;
    assert!(
        now < at + Us::from_ms(400),
        "paused at {at}, 200 ms after resuming {now}"
    );
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_keyframe_seek_keeps_decoded_sound_in_sync() {
    // Nothing passes through: the AC-3 is decoded, and the lane asks where to keep from
    // before the loader has found the keyframe.
    let cfg = SimConfig {
        passthrough: Vec::new(),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_ms(9_500), SeekMode::Keyframe);
    r.wait(6.0, "playing past the target", |r| {
        r.p().snapshot().position > Us::from_ms(10_500)
    });
    let w = r.world.lock().unwrap();
    let worst = worst_sync(&w, Us::from_ms(8_300), Us::from_ms(10_500));
    drop(w);
    assert!(
        worst.is_some_and(|w| w < Us::from_ms(40)),
        "worst sync {worst:?}"
    );
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn scrubbing_a_local_file_shows_keyframes_then_plays_on() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "some pictures", |r| r.shown_from(Us::ZERO) >= 12);
    let flushes = r.world.lock().unwrap().audio_flushes;
    let heard = r.last_heard();
    for ms in [4_200, 9_100, 15_900] {
        let to = Us::from_ms(ms);
        r.p().scrub(to);
        // Keyframes every 2 s from 0.005 s.
        let kf = Us((ms - 5) / 2_000 * 2_000_000 + 5_000);
        r.wait(2.0, "the preview", |r| {
            r.world.lock().unwrap().shown.last().map(|s| s.0) == Some(kf)
        });
        assert_eq!(r.p().snapshot().position, to);
    }
    // The sound held still the whole time, with no flush per step.
    assert!(r.last_heard() <= heard + Us::from_ms(100));
    assert!(r.world.lock().unwrap().audio_flushes - flushes <= 1);
    assert_eq!(r.p().snapshot().stats.scrub_frames, 3);
    let to = Us::from_ms(15_900);
    r.p().commit_scrub(to, SeekMode::Exact);
    r.wait(4.0, "playing on", |r| r.shown_from(to) >= 24);
    let s = r.p().snapshot();
    assert!(!s.scrubbing && s.phase == Some(Phase::Ready));
    assert!(r.last_heard() > to);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_skip_inside_a_long_gop_lands_exactly_forward() {
    // Keyframes at 0 and 12.5 s only: nothing in [+2.4, +5.6] s of a +4 s skip from ~1 s.
    let mut r = start(LONG_GOP, Options::default());
    r.wait(5.0, "playing a while", |r| {
        r.p().snapshot().position > Us::from_ms(1_000)
    });
    let at = r.p().snapshot().position;
    let shown = r.world.lock().unwrap().shown.len();
    r.p().skip(Us::from_secs(4));
    r.wait(5.0, "ready again", |r| {
        r.phase() == Some(Phase::Ready) && r.p().snapshot().position > at + Us::from_secs(4)
    });
    // The first picture after the skip is the exact target: not the keyframe at 0.
    let first = r.world.lock().unwrap().shown[shown..]
        .iter()
        .map(|s| s.0)
        .find(|&p| p > at + Us::from_secs(2) || p < at - Us::from_ms(500));
    assert!(
        first.is_some_and(|p| p >= at + Us::from_ms(3_900)),
        "first picture after the skip {first:?} (from {at})"
    );
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_skip_lands_on_a_keyframe_near_its_target() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "playing a while", |r| {
        r.p().snapshot().position > Us::from_ms(1_000)
    });
    let at = r.p().snapshot().position;
    let shown = r.world.lock().unwrap().shown.len();
    r.p().skip(Us::from_secs(10));
    r.wait(5.0, "frames after the skip", |r| {
        r.shown_from(at + Us::from_secs(6)) >= 12
    });
    let first = r.world.lock().unwrap().shown[shown..]
        .iter()
        .map(|s| s.0)
        .find(|&p| p > at + Us::from_secs(3))
        .unwrap();
    assert!(r.opened().keyframes.contains(&first), "landed on {first}");
    assert!(first > at + Us::from_secs(6) && first < at + Us::from_secs(14));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn the_report_tells_a_start_a_seek_and_a_failed_open() {
    let r = start(MKV, Options::default());
    r.wait(5.0, "the first picture", |r| r.first_frame());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(10), SeekMode::Keyframe);
    r.wait(5.0, "the seek's picture", |r| {
        r.p().report().contains("\"seek_frame\"")
    });
    let j = r.p().report();
    for want in [
        "\"outcome\":\"playing\"",
        "\"start_source\"",
        "\"start_video_decoder\"",
        "\"start_audio_path\"",
        "\"start_fed\"",
        "\"start_decoded\",\"to_go_ms=0\"",
        "\"first_frame\"",
        "\"first_audio\"",
        "\"seeks\":1",
        "\"seek\",\"to_ms=10000 ",
    ] {
        assert!(j.contains(want), "{want} missing from {j}");
    }
    assert!(j.contains(&format!("\"attempt\":\"{}\"", r.p().attempt_id())));
    r.p().mark_closed();
    assert!(r.p().report().contains("\"outcome\":\"closed\""));

    // A file that isn't there: a failed start, with its reason.
    let bad = start("/nonexistent/film.mkv", Options::default());
    bad.wait(5.0, "failure", |r| r.phase() == Some(Phase::Failed));
    let j = bad.p().report();
    assert!(j.contains("\"outcome\":\"failed_start\""), "{j}");
    assert!(j.contains("\"cause\":\"connection\""), "{j}");
    assert!(j.contains("\"first_frame_ms\":null"), "{j}");
}

/// Every scenario in `tests/scenarios` (from `core-engine diag --scenario`) replays on
/// the test clip without the player failing, and it plays on afterwards.
#[test]
fn reported_scenarios_replay_without_failing() {
    use playback::player::report::{parse_scenario, replay_step};
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/scenarios");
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
        let from = r.p().snapshot().position;
        r.wait(5.0, "playing on", |r| r.p().snapshot().position > from);
        let j = r.p().report();
        assert!(!j.contains("\"outcome\":\"failed"), "{}: {j}", f.display());
    }
}

#[test]
fn a_failing_video_decoder_is_named_in_the_report() {
    // Every decoder fails at its first picture: replacing it doesn't help.
    let cfg = SimConfig {
        video_errors: (1..=200).collect(),
        ..Default::default()
    };
    let r = start_on(MKV, Options::default(), cfg);
    r.wait(10.0, "failed", |r| r.phase() == Some(Phase::Failed));
    let j = r.p().report();
    assert!(j.contains("\"cause\":\"video_decoder\""), "{j}");
    assert!(j.contains("\"outcome\":\"failed"), "{j}");
}

#[test]
fn the_report_tells_track_choices_by_language() {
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
    let j = r.p().report();
    assert!(j.contains("\"choice_audio\""), "{j}");
    assert!(j.contains("|auto\""), "{j}");
    let other = opened
        .tracks
        .iter()
        .find(|t| t.kind == shared::media::Kind::Audio && Some(t.id) != opened.audio)
        .unwrap();
    r.p().select_audio(other.id);
    r.wait(5.0, "the picked sound", |r| {
        r.p().report().contains("|picked\"")
    });
    let j = r.p().report();
    assert!(j.contains(&format!("\"{}|", other.language)), "{j}");
}

/// A display size given as a bare ratio (DisplayUnit 3) reaches the app as the shape of the
/// pixels.
#[test]
fn a_ratio_in_the_file_shapes_the_picture() {
    let mut film = std::fs::read(MKV).unwrap();
    // The clip is 96×64. Its colour settings (15 bytes) make room for "3:1, as a ratio".
    let colour = [0x55, 0xB0, 0x8C];
    let at = film.windows(3).position(|w| w == colour).unwrap();
    let ratio = [
        0x54, 0xB0, 0x81, 3, 0x54, 0xBA, 0x81, 1, 0x54, 0xB2, 0x81, 3, 0xEC, 0x81, 0,
    ];
    film[at..at + 15].copy_from_slice(&ratio);
    let file = std::env::temp_dir().join(format!("player-ratio-{}.mkv", std::process::id()));
    std::fs::write(&file, film).unwrap();
    let pixels = |r: &Run| {
        let events = r.events.lock().unwrap();
        events.iter().find_map(|e| match e {
            &Event::VideoSize { aspect, .. } => Some(aspect),
            _ => None,
        })
    };
    for (film, shape) in [(file.to_str().unwrap(), 2.0), (MKV, 1.0)] {
        let r = start(film, Options::default());
        r.wait(5.0, "the picture's size", |r| pixels(r).is_some());
        assert_eq!(pixels(&r), Some(shape), "{film}");
    }
    let _ = std::fs::remove_file(&file);
}
