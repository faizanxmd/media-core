//! HeadStart over `core://`: the film opened, sought and its start loaded before Play, then
//! handed to the player as it is.
//!
//! The tests here run one at a time: some count the process's threads.

use crate::common;
use crate::util;

use common::*;
use playback::player::{HeadStart, HeadStartState, Options, Phase};
use shared::Us;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use util::*;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn one_at_a_time() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner())
}

fn at(start: Us) -> Options {
    Options {
        start_at: start,
        ..Options::default()
    }
}

/// Waits for `f`, failing after `secs`.
fn until(secs: f64, what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Threads a head start or its connection may leave behind.
fn session_threads() -> usize {
    threads_named("cp-head-start") + threads_named("cp-core-stream")
}

/// Press Play to the first picture, as the stats measured it, and as the test saw it.
fn first_picture(r: &Run, pressed: Instant) -> (u32, Duration) {
    r.wait(5.0, "the first picture", |r| r.first_frame());
    let seen = pressed.elapsed();
    (r.p().snapshot().stats.startup_ms, seen)
}

#[test]
#[ignore = "slow soak"]
fn play_takes_over_the_session_without_a_new_connection_or_seek() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let start = Us::from_ms(9_500); // mid-GOP: the keyframe is at 8.005 s
    let dev = sim();
    let pw = HeadStart::begin(&srv.url(FILM), dev.clone(), at(start));
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Ready);
    assert!(pw.loaded() >= Us::from_ms(800), "loaded {}", pw.loaded());
    let before = srv.stats();
    assert_eq!((before.connections, before.seeks), (1, 1), "{before:?}");

    let pressed = Instant::now();
    let mut r = start_prepared(pw, dev, at(start));
    let (startup, seen) = first_picture(&r, pressed);
    eprintln!("head start: Play to first picture {seen:?} (stats {startup} ms)");
    r.wait(5.0, "playing on", |r| r.shown_from(start) >= 24);
    let after = srv.stats();
    assert_eq!(after.connections, 1, "a second connection: {after:?}");
    assert_eq!(after.seeks, 1, "the player sought again: {after:?}");
    assert_eq!(after.opens_cold + after.opens_forked, 1);
    let s = r.p().snapshot();
    assert!(s.stats.head_started);
    assert_eq!(s.phase, Some(Phase::Ready));
    // Exact: nothing before the start is shown.
    let first = r.world.lock().unwrap().shown.first().map(|s| s.0).unwrap();
    assert!(first >= start - Us::from_ms(42), "first picture {first}");
    assert!(startup < 300, "startup {startup} ms");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn play_with_a_head_start_beats_a_cold_open() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    // A link with a round trip of about 40 ms each way, as weak Wi-Fi.
    let srv = lib.serve();
    let slow = proxy(srv.addr(), |_| Leg {
        delay: Duration::from_millis(40),
        cut: None,
        ..Leg::default()
    });
    let url = slow.url(&srv, FILM);

    let pressed = Instant::now();
    let mut cold = start(&url, Options::default());
    let (cold_ms, cold_seen) = first_picture(&cold, pressed);
    cold.close();

    let dev = sim();
    let pw = HeadStart::begin(&url, dev.clone(), Options::default());
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Ready);
    let pressed = Instant::now();
    let mut warm = start_prepared(pw, dev, Options::default());
    let (warm_ms, warm_seen) = first_picture(&warm, pressed);
    eprintln!(
        "Play to first picture: cold {cold_seen:?} ({cold_ms} ms), head start {warm_seen:?} ({warm_ms} ms)"
    );
    assert!(
        warm_seen < cold_seen,
        "head start {warm_seen:?}, cold {cold_seen:?}"
    );
    assert!(warm_ms < 40, "head start startup {warm_ms} ms");
    assert!(warm.errors().is_empty(), "{:?}", warm.errors());
    warm.close();
}

#[test]
#[ignore = "slow soak"]
fn play_pressed_mid_open_waits_for_it() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    // The server's answers take 300 ms to start coming: Play is pressed while opening.
    let slow = proxy(srv.addr(), |_| Leg {
        delay: Duration::from_millis(300),
        cut: None,
        ..Leg::default()
    });
    let dev = sim();
    let pw = HeadStart::begin(&slow.url(&srv, FILM), dev.clone(), Options::default());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(pw.state(), HeadStartState::Opening);
    let mut r = start_prepared(pw, dev, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "a second of pictures", |r| {
        r.shown_from(Us::ZERO) >= 24
    });
    let s = srv.stats();
    assert_eq!(
        slow.connections.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!((s.connections, s.seeks), (1, 1), "{s:?}");
    assert!(r.p().snapshot().stats.head_started);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

/// Play pressed while the head start is still loading its start: it hands over at once with what
/// it has, and the player reads on from the same session, no picture lost or shown twice.
#[test]
fn play_pressed_mid_load_takes_over_at_once() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    // A slow link: the film's start takes a second or more to come.
    let slow = proxy(srv.addr(), |_| Leg {
        trickle: Some((1_000, Duration::from_millis(40))),
        ..Leg::default()
    });
    let dev = sim();
    let pw = HeadStart::begin(&slow.url(&srv, FILM), dev.clone(), Options::default());
    until(5.0, "loading", || pw.state() == HeadStartState::Loading);
    until(5.0, "some loaded", || pw.loaded() > Us::ZERO);
    assert!(pw.loaded() < Us::from_ms(1500), "loaded {}", pw.loaded());
    let pressed = Instant::now();
    let mut r = start_prepared(pw, dev, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let took = pressed.elapsed();
    r.wait(10.0, "three seconds of pictures", |r| {
        r.shown_from(Us::ZERO) >= 72
    });
    let s = r.p().snapshot();
    assert!(
        s.stats.head_started && s.stats.head_start_early,
        "{:?}",
        s.stats
    );
    let st = srv.stats();
    assert_eq!((st.connections, st.seeks), (1, 1), "{st:?}");
    assert_eq!(
        slow.connections.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    // Every picture once, in order, none missing (24 a second).
    let w = r.world.lock().unwrap();
    let shown: Vec<Us> = w.shown.iter().map(|s| s.0).take(72).collect();
    assert_eq!(w.dropped, 0);
    assert!(shown[0] < Us::from_ms(42), "first picture {}", shown[0]);
    for p in shown.windows(2) {
        let step = p[1] - p[0];
        assert!(
            step > Us::ZERO && step < Us::from_ms(60),
            "{} then {}",
            p[0],
            p[1]
        );
    }
    drop(w);
    eprintln!("mid-load Play: ready after {took:?}");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn dropping_a_head_start_mid_open_lets_everything_go_at_once() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let base = session_threads();
    // The server never gets a word out in time: the head start sits in its handshake.
    let stuck = proxy(srv.addr(), |_| Leg {
        delay: Duration::from_secs(30),
        cut: None,
        ..Leg::default()
    });
    let pw = HeadStart::begin(&stuck.url(&srv, FILM), sim(), Options::default());
    until(2.0, "the connection", || srv.open_connections() == 1);
    assert_eq!(pw.state(), HeadStartState::Opening);
    let t = Instant::now();
    drop(pw);
    let took = t.elapsed();
    assert!(took < Duration::from_millis(50), "drop took {took:?}");
    until(1.0, "the head start's thread to end", || {
        session_threads() == base
    });
    until(1.0, "the connection to close", || {
        srv.open_connections() == 0
    });
}

#[test]
#[ignore = "slow soak"]
fn dropping_a_ready_head_start_closes_its_connection() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let base = session_threads();
    let pw = HeadStart::begin(&srv.url(FILM), sim(), Options::default());
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Ready);
    assert!(
        session_threads() > base,
        "its connection's reader is running"
    );
    assert_eq!(srv.open_connections(), 1);
    let t = Instant::now();
    drop(pw);
    assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
    until(1.0, "the reader thread to end", || {
        session_threads() == base
    });
    until(1.0, "the connection to close", || {
        srv.open_connections() == 0
    });
    // The film stays warm on the server for the next one.
    assert_eq!(srv.cached_films(), 1);
}

#[test]
#[ignore = "slow soak"]
fn closing_the_player_while_it_waits_for_the_head_start_is_quick() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let base = session_threads();
    let stuck = proxy(srv.addr(), |_| Leg {
        delay: Duration::from_secs(30),
        cut: None,
        ..Leg::default()
    });
    let dev = sim();
    let pw = HeadStart::begin(&stuck.url(&srv, FILM), dev.clone(), Options::default());
    let mut r = start_prepared(pw, dev, Options::default());
    std::thread::sleep(Duration::from_millis(100));
    assert!(r.close() < Duration::from_millis(300));
    until(1.0, "the session's threads to end", || {
        session_threads() == base
    });
    until(1.0, "the connection to close", || {
        srv.open_connections() == 0
    });
}

#[test]
#[ignore = "slow soak"]
fn a_head_start_cut_off_by_the_network_falls_back_to_a_fresh_open() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    // The first connection drops a few packets in; the next is fine.
    let flaky = proxy(srv.addr(), |n| Leg {
        delay: Duration::ZERO,
        cut: (n == 0).then_some(3_000),
        ..Leg::default()
    });
    let dev = sim();
    let pw = HeadStart::begin(&flaky.url(&srv, FILM), dev.clone(), Options::default());
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Failed);
    assert!(pw.error().is_some());
    let mut r = start_prepared(pw, dev, Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "a second of pictures", |r| {
        r.shown_from(Us::ZERO) >= 24
    });
    assert_eq!(
        flaky.connections.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert!(!r.p().snapshot().stats.head_started);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_refused_head_start_fails_the_player_with_its_reason() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let dev = sim();
    let pw = HeadStart::begin(
        &srv.url("Movies/missing.mkv"),
        dev.clone(),
        Options::default(),
    );
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Failed);
    let mut r = start_prepared(pw, dev, Options::default());
    r.wait(5.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert!(
        r.errors().iter().any(|e| e.contains("no such file")),
        "{:?}",
        r.errors()
    );
    // Not tried again: a refusal stands.
    assert_eq!(srv.stats().connections, 1);
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_different_start_reuses_the_connection_but_seeks_again() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let dev = sim();
    let pw = HeadStart::begin(&srv.url(FILM), dev.clone(), at(Us::ZERO));
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Ready);
    // The app resumes from where the viewer stopped instead.
    let start = Us::from_secs(12);
    let mut r = start_prepared(pw, dev, at(start));
    r.wait(5.0, "frames from the resume point", |r| {
        r.shown_from(start) >= 12
    });
    let s = srv.stats();
    assert_eq!((s.connections, s.seeks), (1, 2), "{s:?}");
    let first = r.world.lock().unwrap().shown.first().map(|s| s.0).unwrap();
    assert!(first >= start - Us::from_ms(42), "first picture {first}");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_head_start_on_a_local_file_works_the_same() {
    let _one = one_at_a_time();
    let dev = sim();
    let pw = HeadStart::begin(MKV_CLIP, dev.clone(), at(Us::from_secs(4)));
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Ready);
    let mut r = start_prepared(pw, dev, at(Us::from_secs(4)));
    r.wait(5.0, "frames", |r| r.shown_from(Us::from_secs(4)) >= 24);
    assert!(r.p().snapshot().stats.head_started);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

const MKV_CLIP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../shared/tests/data/clip.mkv");

#[test]
fn an_idle_head_start_releases_background_work_and_play_reuses_the_same_session() {
    let _one = one_at_a_time();
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let gate = &srv.app().activity;
    let dev = sim();
    let pos = Us::from_ms(9_500);
    let pw = HeadStart::begin(&srv.url(FILM), dev.clone(), at(pos));
    assert_eq!(pw.wait(Duration::from_secs(10)), HeadStartState::Ready);
    assert!(pw.loaded() >= Options::default().resume_after);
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
    assert!(r.p().snapshot().stats.head_started);
    assert_eq!(srv.stats().connections, 1);
    assert!(r.errors().is_empty());
    r.close();
    until(5.0, "closed", || gate.all_sessions().is_empty());
    assert!(!gate.is_playing());
}
