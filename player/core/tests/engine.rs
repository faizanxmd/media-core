//! The whole engine on simulated hardware, against a tiny generated clip
//! (20 s, 96x64 H.264 with B-frames, 2 s GOPs, AC-3 stereo; `tests/data`).

use coreplayer::engine::{Event, Options, Phase, Player, SeekMode};
use coreplayer::sim::{SimConfig, SimPlatform, World};
use coreplayer::Us;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MKV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv");
const MP4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mp4");

struct Run {
    player: Option<Player>,
    events: Arc<Mutex<Vec<Event>>>,
    world: Arc<Mutex<World>>,
}

fn start(uri: &str, opts: Options) -> Run {
    start_on(uri, opts, SimConfig::default())
}

fn start_on(uri: &str, opts: Options, cfg: SimConfig) -> Run {
    let platform = Arc::new(SimPlatform::new(cfg));
    let world = platform.world.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    let player = Player::open(
        uri,
        platform,
        Arc::new(move |ev: Event| e.lock().unwrap().push(ev)),
        opts,
    );
    Run {
        player: Some(player),
        events,
        world,
    }
}

impl Run {
    fn p(&self) -> &Player {
        self.player.as_ref().unwrap()
    }

    /// Waits until `f` holds, failing the test with `what` after `secs`.
    fn wait(&self, secs: f64, what: &str, f: impl Fn(&Run) -> bool) {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while !f(self) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; snapshot {:?}; events {:?}",
                self.p().snapshot(),
                self.phases()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn phase(&self) -> Option<Phase> {
        self.p().snapshot().phase
    }

    fn phases(&self) -> Vec<Phase> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Phase(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    fn errors(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Error { kind, message } => Some(format!("{kind}: {message}")),
                _ => None,
            })
            .collect();
        out.extend(self.world.lock().unwrap().errors.iter().cloned());
        out
    }

    fn shown_from(&self, t: Us) -> usize {
        self.world
            .lock()
            .unwrap()
            .shown
            .iter()
            .filter(|(pts, _)| *pts >= t)
            .count()
    }

    /// Closes the player and returns how long that took.
    fn close(&mut self) -> Duration {
        let t = Instant::now();
        drop(self.player.take());
        t.elapsed()
    }
}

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
fn plays_mkv() {
    plays(MKV);
}

#[test]
fn plays_mp4() {
    plays(MP4);
}

#[test]
fn close_during_open_is_quick() {
    let mut r = start(MKV, Options::default());
    assert!(r.close() < Duration::from_millis(500));
}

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
fn exact_seek_into_the_last_frame_ends() {
    let mut r = start(MKV, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_ms(19_990), SeekMode::Exact);
    r.wait(5.0, "ended", |r| r.phase() == Some(Phase::Ended));
    r.close();
}

#[test]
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
fn decoder_that_stays_frozen_fails() {
    let cfg = SimConfig {
        freeze_after_flush: (2..20).collect(),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(12), SeekMode::Exact);
    r.wait(15.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert!(r.errors().iter().any(|e| e.starts_with("platform")));
    assert!(r.close() < Duration::from_secs(1));
}

/// Text of the last cues event.
fn last_cues(r: &Run) -> Option<String> {
    r.events.lock().unwrap().iter().rev().find_map(|e| match e {
        Event::Cues(c) => Some(
            c.iter()
                .filter_map(|c| match &c.body {
                    coreplayer::subtitle::Body::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("|"),
        ),
        _ => None,
    })
}

#[test]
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

const GAP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/gap.mkv");
/// 18 s of picture with one keyframe every 12.5 s, and 20 s of sound.
const LONG_GOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/longgop.mkv");

/// How far apart picture and sound were for frames shown with pts in `from..to`: the worst
/// difference between a frame's pts and the media time heard when it was on screen.
fn worst_sync(w: &World, from: Us, to: Us) -> Option<Us> {
    let heard = &w.heard;
    let at = |ns: i64| -> Option<Us> {
        let i = heard.partition_point(|h| h.0 <= ns);
        let (a, b) = (*heard.get(i.checked_sub(1)?)?, *heard.get(i)?);
        (b.0 - a.0 < 50_000_000).then(|| a.1 + Us((ns - a.0) / 1000))
    };
    w.shown
        .iter()
        .filter(|(pts, _)| (from..to).contains(pts))
        .filter_map(|(pts, ns)| at(*ns).map(|h| Us((*pts - h).0.abs())))
        .max()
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
fn a_seek_past_the_last_picture_ends() {
    // The sound runs 2 s past the picture: an exact seek there finds no frame to stop on.
    let mut r = start(LONG_GOP, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_ms(19_000), SeekMode::Exact);
    r.wait(5.0, "ended", |r| r.phase() == Some(Phase::Ended));
    r.close();
}

#[test]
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
