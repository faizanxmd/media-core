//! Prewarm over `core://`: mid-load handover and idle background-gate release.

use crate::common::*;
use crate::util::*;
use coreplayer::engine::{Options, Phase, Prewarm, PrewarmState};
use coreplayer::Us;
use std::time::{Duration, Instant};

fn at(start: Us) -> Options {
    Options {
        start_at: start,
        ..Options::default()
    }
}

fn until(secs: f64, what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn play_pressed_mid_load_takes_over_at_once() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let slow = proxy(srv.addr(), |_| Leg {
        trickle: Some((1_000, Duration::from_millis(40))),
        ..Leg::default()
    });
    let dev = sim();
    let pw = Prewarm::start(&slow.url(&srv, FILM), dev.clone(), Options::default());
    until(5.0, "loading", || pw.state() == PrewarmState::Loading);
    until(5.0, "some loaded", || pw.loaded() > Us::ZERO);
    let mut r = start_prepared(pw, dev, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(10.0, "three seconds of pictures", |r| {
        r.shown_from(Us::ZERO) >= 72
    });
    let s = r.p().snapshot();
    assert!(s.stats.prewarmed && s.stats.prewarm_early);
    assert_eq!(srv.stats().connections, 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn idle_prewarm_releases_background_work_and_play_reuses_the_same_session() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let gate = &srv.app().activity;
    let dev = sim();
    let pos = Us::from_ms(9_500);
    let pw = Prewarm::start(&srv.url(FILM), dev.clone(), at(pos));
    assert_eq!(pw.wait(Duration::from_secs(10)), PrewarmState::Ready);
    until(5.0, "idle session", || !gate.should_yield_background());
    let open = gate.all_sessions();
    assert_eq!(open.len(), 1);
    assert!(gate.active_sessions().is_empty());
    let mut r = start_prepared(pw, dev, at(pos));
    until(5.0, "active handover", || gate.is_playing());
    assert_eq!(gate.active_sessions()[0].session_id, open[0].session_id);
    r.wait(5.0, "past primed packets", |r| {
        r.shown_from(pos + Us::from_secs(3)) >= 2
    });
    assert!(r.p().snapshot().stats.prewarmed);
    assert_eq!(srv.stats().connections, 1);
    assert!(r.errors().is_empty());
    r.close();
    until(5.0, "closed", || gate.all_sessions().is_empty());
}
