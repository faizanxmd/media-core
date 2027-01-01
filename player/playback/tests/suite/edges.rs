//! The edges: files whose sound and picture end apart, hardware that fails in every way TVs
//! have been seen to, and networks that go away mid-film. Each test says what must hold.

use crate::common;

use common::*;
use playback::decoding::audio::encoding;
use playback::player::{Event, Options, Phase, Player, SeekMode};
use playback::sim::{SimConfig, SimPlatform};
use shared::bytes::HttpOptions;
use shared::media::{Kind, TrackId};
use shared::Us;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn audio_track(r: &Run, mime: &str) -> TrackId {
    r.opened()
        .tracks
        .iter()
        .find(|t| t.kind == Kind::Audio && t.mime == mime)
        .unwrap_or_else(|| panic!("no {mime} track"))
        .id
}

fn switched_to(r: &Run, id: TrackId) -> bool {
    r.events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, Event::TracksChanged { audio: Some(a), .. } if *a == id))
}

/// Phases after the first time the player was ready.
fn phases_after_ready(r: &Run) -> Vec<Phase> {
    let p = r.phases();
    let i = p.iter().position(|p| *p == Phase::Ready).unwrap_or(p.len());
    p[i..].to_vec()
}

// ---- Endings ----

#[test]
#[ignore = "slow soak"]
fn sound_that_ends_first_lets_the_picture_play_on() {
    let mut r = start(
        SHORT_SOUND,
        Options {
            start_at: Us::from_ms(6_500),
            ..Default::default()
        },
    );
    r.wait(18.0, "the end", |r| r.phase() == Some(Phase::Ended));
    let n = r.shown_between(Us::from_secs(9), Us::from_secs(19));
    assert!(n >= 236, "{n} of 240 pictures shown after the sound ended");
    assert!(r.last_shown() >= Some(Us::from_ms(19_950)));
    // At the film's own pace, not caught up in a rush after a freeze.
    let w = r.world.lock().unwrap();
    let at = |t: Us| w.shown.iter().find(|s| s.0 >= t).unwrap().1;
    let took = (at(Us::from_secs(19)) - at(Us::from_secs(9))) as f64 / 1e9;
    assert!(
        (took - 10.0).abs() < 0.15,
        "10 s of picture took {took:.3} s"
    );
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_seek_past_the_end_of_the_sound_plays_the_picture() {
    // Read-ahead shorter than the stretch without sound: the loader must find the picture.
    let mut r = start(
        SHORT_SOUND,
        Options {
            buffer_ahead: Us::from_secs(4),
            ..Default::default()
        },
    );
    r.wait(5.0, "2 s in", |r| {
        r.p().snapshot().position > Us::from_secs(2)
    });
    r.p().seek(Us::from_secs(15), SeekMode::Exact);
    r.wait(5.0, "playing at 15 s", |r| {
        r.shown_from(Us::from_ms(15_500)) > 0
    });
    r.wait(7.0, "the end", |r| r.phase() == Some(Phase::Ended));
    let n = r.shown_between(Us::from_secs(15), Us::from_ms(19_500));
    assert!(n >= 105, "{n} of 108 pictures");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_film_without_sound_plays_to_its_last_picture() {
    let mut r = start(
        PICTURE,
        Options {
            start_at: Us::from_secs(17),
            ..Default::default()
        },
    );
    r.wait(6.0, "the end", |r| r.phase() == Some(Phase::Ended));
    assert!(
        r.last_shown() >= Some(Us::from_ms(19_950)),
        "ended at {:?}",
        r.last_shown()
    );
    let n = r.shown_between(Us::from_ms(17_500), Us::from_secs(20));
    assert!(n >= 59, "{n} of 60 pictures");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn the_last_picture_is_shown_before_the_end() {
    let mut r = start(
        MKV,
        Options {
            start_at: Us::from_secs(18),
            ..Default::default()
        },
    );
    r.wait(6.0, "the end", |r| r.phase() == Some(Phase::Ended));
    assert!(
        r.last_shown() >= Some(Us::from_ms(19_950)),
        "ended at {:?}",
        r.last_shown()
    );
    r.close();
}

// ---- Hardware that fails ----

#[test]
#[ignore = "slow soak"]
fn a_sound_decoder_that_fails_is_replaced() {
    let cfg = SimConfig {
        passthrough: Vec::new(),
        audio_errors: vec![80],
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(8.0, "the decoder to fail", |r| {
        r.world.lock().unwrap().audio_failures == 1
    });
    let at = r.last_heard();
    r.wait(3.0, "sound again", |r| {
        r.last_heard() > at + Us::from_secs(1)
    });
    assert_eq!(r.world.lock().unwrap().audio_decoders, 2);
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn flushes_that_fail_do_not_stop_playback() {
    let cfg = SimConfig {
        passthrough: Vec::new(),
        video_flush_errors: vec![1, 2],
        audio_flush_errors: vec![1, 2],
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(6.0, "2 s in", |r| {
        r.p().snapshot().position > Us::from_secs(2)
    });
    r.p().seek(Us::from_secs(12), SeekMode::Exact);
    r.wait(6.0, "playing from 12 s", |r| {
        r.shown_from(Us::from_ms(12_500)) > 0
    });
    r.wait(3.0, "sound from 12 s", |r| {
        r.last_heard() > Us::from_ms(12_500)
    });
    let w = r.world.lock().unwrap();
    assert!(
        w.decoder_flushes < 8 && w.audio_flushes < 8,
        "{} and {} flushes: a spin",
        w.decoder_flushes,
        w.audio_flushes
    );
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_new_sound_output_that_dies_at_once_is_tried_again() {
    // The HDMI link takes a moment to come back: the first two outputs after it dropped are
    // dead from the start.
    let cfg = SimConfig {
        audio_deaths: vec![150],
        dead_after_death: 2,
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(8.0, "the output to die", |r| {
        r.world.lock().unwrap().audio_deaths == 1
    });
    let at = r.last_heard();
    r.wait(4.0, "sound again", |r| {
        r.last_heard() > at + Us::from_secs(1)
    });
    let w = r.world.lock().unwrap();
    assert!(w.audio_outputs >= 4, "{} outputs", w.audio_outputs);
    // The output died, not the TV's taste for compressed sound: it still decodes it.
    assert_eq!(w.outputs.last(), Some(&encoding::AC3));
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_panic_in_the_sound_fails_so_the_app_can_fall_back() {
    let cfg = SimConfig {
        audio_panics: vec![60],
        ..Default::default()
    };
    let mut r = start_on(DUAL, Options::default(), cfg);
    r.wait(8.0, "failed", |r| r.phase() == Some(Phase::Failed));
    // Asking for the other sound changes nothing: failed is final.
    let fre = audio_track(&r, "audio/mp4a-latm");
    r.p().select_audio(fre);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.phase(), Some(Phase::Failed));
    assert!(r.close() < Duration::from_secs(1));
}

// ---- Tracks that can't play here: fail, so the app falls back, never silence or black ----

#[test]
#[ignore = "slow soak"]
fn sound_that_cannot_play_here_fails_at_open() {
    let cfg = SimConfig {
        passthrough: Vec::new(),
        unsupported: vec!["audio/ac3"],
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert!(
        r.errors().iter().any(|e| e.starts_with("unsupported")),
        "{:?}",
        r.errors()
    );
    assert!(!r.phases().contains(&Phase::Ready));
    assert!(r.world.lock().unwrap().shown.is_empty());
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn a_picture_that_cannot_play_here_fails_at_open() {
    let cfg = SimConfig {
        unsupported: vec!["video/avc"],
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert!(!r.phases().contains(&Phase::Ready));
    assert!(r.world.lock().unwrap().heard.is_empty());
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn refused_passthrough_with_no_decoder_fails() {
    let cfg = SimConfig {
        refuse_passthrough: true,
        unsupported: vec!["audio/ac3"],
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(8.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert_eq!(r.world.lock().unwrap().refused_outputs, 1);
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn failed_is_final() {
    // Every decoder fails at its first picture.
    let cfg = SimConfig {
        video_errors: (1..=200).collect(),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(10.0, "failed", |r| r.phase() == Some(Phase::Failed));
    std::thread::sleep(Duration::from_millis(200));
    let made = r.world.lock().unwrap().video_decoders;
    let phases = r.phases().len();
    r.p().seek(Us::from_secs(5), SeekMode::Exact);
    r.p().pause();
    r.p().play();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(r.phase(), Some(Phase::Failed));
    assert_eq!(&r.phases()[phases..], &[] as &[Phase]);
    assert_eq!(r.world.lock().unwrap().video_decoders, made);
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn a_decoder_that_freezes_mid_film_is_replaced() {
    // Freezes after 60 pictures, and a flush doesn't bring it back.
    let cfg = SimConfig {
        freeze_after_frames: Some((60, 1)),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(12.0, "pictures from a new decoder", |r| {
        r.world.lock().unwrap().video_decoders == 2 && r.shown_from(Us::from_ms(4_000)) > 24
    });
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn closing_after_the_app_panicked_is_quick() {
    // The app's listener throws (a JNI callback gone wrong) on the control thread.
    let platform = Arc::new(SimPlatform::new(SimConfig::default()));
    let thrown = Arc::new(Mutex::new(false));
    let t = thrown.clone();
    let player = Player::open(
        MKV,
        platform,
        Arc::new(move |e: Event| {
            if matches!(e, Event::FirstFrame) && !std::mem::replace(&mut *t.lock().unwrap(), true) {
                panic!("the app threw");
            }
        }),
        Options::default(),
    );
    let end = Instant::now() + Duration::from_secs(5);
    while !*thrown.lock().unwrap() {
        assert!(Instant::now() < end, "no first frame");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    drop(player);
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
}

// ---- The network ----

fn trickling() -> (Server, Options) {
    // Three times faster than the film plays: the buffer grows, but never holds it all.
    let s = serve(
        Arc::new(std::fs::read(MKV).unwrap()),
        Mood::Trickles(40 << 10),
    );
    let opts = Options {
        http: HttpOptions {
            read_timeout: Duration::from_secs(1),
            ..small_cache()
        },
        ..Default::default()
    };
    (s, opts)
}

#[test]
#[ignore = "slow soak"]
fn a_network_outage_mid_film_never_reaches_the_screen() {
    let (s, opts) = trickling();
    let mut r = start(&s.url, opts);
    r.wait(6.0, "3 s in", |r| {
        r.p().snapshot().position > Us::from_secs(3)
    });
    let ahead = r.p().snapshot().buffered - r.p().snapshot().position;
    assert!(ahead > Us::from_secs(5), "only {ahead} loaded");
    let flushes = r.world.lock().unwrap().decoder_flushes;
    s.fault(Some(Mood::Hangs));
    std::thread::sleep(Duration::from_secs(3));
    s.fault(None);
    r.wait(12.0, "12 s in", |r| {
        r.p().snapshot().position > Us::from_secs(12)
    });
    assert_eq!(phases_after_ready(&r), vec![Phase::Ready]);
    assert_eq!(r.world.lock().unwrap().decoder_flushes, flushes);
    let n = r.shown_between(Us::from_secs(4), Us::from_secs(11));
    assert!(n >= 166, "{n} of 168 pictures");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_film_goes_on_by_itself_after_the_network_was_gone_for_half_a_minute() {
    let (s, mut opts) = trickling();
    opts.buffer_ahead = Us::from_secs(3);
    let mut r = start(&s.url, opts);
    r.wait(6.0, "3 s in", |r| {
        r.p().snapshot().position > Us::from_secs(3)
    });
    s.fault(Some(Mood::Hangs));
    r.wait(10.0, "out of film", |r| r.phase() == Some(Phase::Buffering));
    let at = r.p().snapshot().position;
    std::thread::sleep(Duration::from_secs(25));
    assert_eq!(r.phase(), Some(Phase::Buffering));
    s.fault(None);
    r.wait(15.0, "going on", |r| {
        r.p().snapshot().position > at + Us::from_secs(2)
    });
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_file_gone_mid_film_plays_what_it_has_then_fails() {
    let (s, mut opts) = trickling();
    opts.buffer_ahead = Us::from_secs(5);
    let mut r = start(&s.url, opts);
    r.wait(6.0, "3 s in", |r| {
        r.p().snapshot().position > Us::from_secs(3)
    });
    s.fault(Some(Mood::GoneAfter(0)));
    let had = r.p().snapshot().buffered;
    r.wait(25.0, "failed", |r| r.phase() == Some(Phase::Failed));
    let last = r.last_shown().unwrap();
    assert!(
        last >= had - Us::from_ms(300),
        "stopped at {last} with {had} loaded"
    );
    assert!(
        r.errors().iter().any(|e| e.contains("gone")),
        "{:?}",
        r.errors()
    );
    r.close();
}

// ---- Opening ----

#[test]
#[ignore = "slow soak"]
fn the_position_while_opening_is_where_it_starts() {
    let s = serve(Arc::new(std::fs::read(MKV).unwrap()), Mood::Late(400));
    let mut r = start(
        &s.url,
        Options {
            start_at: Us::from_secs(10),
            ..Default::default()
        },
    );
    let end = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    while r.phase() != Some(Phase::Ready) {
        assert!(Instant::now() < end, "not ready: {:?}", r.phases());
        let p = r.p().snapshot().position;
        if seen.last() != Some(&p) {
            seen.push(p);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        seen.iter().all(|p| *p == Us::from_secs(10)),
        "while opening: {seen:?}"
    );
    r.close();
}

// ---- Switching sound ----

#[test]
#[ignore = "slow soak"]
fn switching_sound_on_a_tv_with_one_decoder() {
    let cfg = SimConfig {
        passthrough: Vec::new(),
        ..Default::default()
    };
    let mut r = start_on(DUAL, Options::default(), cfg);
    r.wait(6.0, "1 s in", |r| {
        r.p().snapshot().position > Us::from_secs(1)
    });
    let fre = audio_track(&r, "audio/mp4a-latm");
    r.p().select_audio(fre);
    r.wait(2.0, "the switch", |r| switched_to(r, fre));
    let at = r.p().snapshot().position;
    r.wait(4.0, "French sound", |r| {
        r.last_heard() > at + Us::from_secs(1)
    });
    assert_eq!(r.world.lock().unwrap().audio_decoders, 2);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_tv_that_turned_passthrough_down_is_not_asked_again() {
    let cfg = SimConfig {
        refuse_passthrough: true,
        ..Default::default()
    };
    let mut r = start_on(DUAL, Options::default(), cfg);
    r.wait(6.0, "1 s in", |r| {
        r.p().snapshot().position > Us::from_secs(1)
    });
    let eng = audio_track(&r, "audio/ac3");
    let fre = audio_track(&r, "audio/mp4a-latm");
    r.p().select_audio(fre);
    r.wait(2.0, "French", |r| switched_to(r, fre));
    std::thread::sleep(Duration::from_millis(500));
    r.events.lock().unwrap().clear();
    r.p().select_audio(eng);
    r.wait(2.0, "English", |r| switched_to(r, eng));
    let at = r.p().snapshot().position;
    r.wait(4.0, "English sound", |r| {
        r.last_heard() > at + Us::from_secs(1)
    });
    assert_eq!(r.world.lock().unwrap().refused_outputs, 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}
