//! Core Player against a real core-engine server on localhost, over `core://`.

use crate::common;
use crate::util;

use common::*;
use coreplayer::container::Demuxer;
use coreplayer::engine::{Options, Phase, Prefs, SeekMode};
use coreplayer::io::{ByteSource, HttpOptions};
use coreplayer::stream::CoreStreamDemuxer;
use coreplayer::{Error, Us};
use std::net::TcpListener;
use std::time::{Duration, Instant};
use util::*;

/// Only a little loaded ahead and kept behind, so seeks and recovery go to the server.
fn lean() -> Options {
    Options {
        buffer_ahead: Us::from_secs(2),
        history: Us::from_ms(500),
        start_after: Us::from_ms(300),
        resume_after: Us::from_ms(600),
        ..Options::default()
    }
}

fn first_shown_after(r: &Run, before: usize) -> Option<Us> {
    r.world.lock().unwrap().shown[before..].first().map(|s| s.0)
}

#[test]
#[ignore = "slow soak"]
fn cold_start_plays() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let t = Instant::now();
    let mut r = start(&srv.url(FILM), Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "a second of frames", |r| r.shown_from(Us::ZERO) >= 24);
    eprintln!("core-engine cold start to 24 frames: {:?}", t.elapsed());
    let o = r.opened();
    assert_eq!(o.tracks.len(), 4);
    assert_eq!(o.keyframes.len(), 10);
    assert_eq!(o.duration.map(|d| d.0 / 100_000), Some(200));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    assert!(r.p().snapshot().stats.network_rate > 0 || srv.stats().bytes_out > 0);
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn plays_mp4_to_the_end() {
    let lib = Library::new();
    lib.add("clip.mp4", "Movies/B/B.mp4");
    let srv = lib.serve();
    let mut r = start(&srv.url("Movies/B/B.mp4"), Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().seek(Us::from_secs(17), SeekMode::Exact);
    r.wait(8.0, "ended", |r| r.phase() == Some(Phase::Ended));
    assert!(r.shown_from(Us::from_secs(19)) > 0);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn exact_seek_lands_on_target() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let to = Us::from_ms(13_500); // mid-GOP and past the buffer: the server seeks
    let before = r.world.lock().unwrap().shown.len();
    let t = Instant::now();
    r.p().seek(to, SeekMode::Exact);
    r.wait(5.0, "frames after the target", |r| r.shown_from(to) >= 12);
    eprintln!("core-engine exact seek to 12 frames: {:?}", t.elapsed());
    let first = first_shown_after(&r, before);
    assert!(
        first.is_some_and(|p| p >= to - Us::from_ms(42)),
        "first frame after the seek {first:?}"
    );
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn keyframe_seek_lands_on_the_keyframe_before() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let to = Us::from_ms(13_500);
    let before = r.world.lock().unwrap().shown.len();
    r.p().seek(to, SeekMode::Keyframe);
    r.wait(5.0, "frames from the keyframe", |r| {
        r.shown_from(Us::from_secs(12)) >= 12
    });
    let first = first_shown_after(&r, before).unwrap();
    // Keyframes every 2 s from 0.005 s: the one before 13.5 s is at 12.005 s.
    assert!(
        first >= Us::from_secs(12) && first < to,
        "first frame {first}"
    );
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn rapid_scrubbing_settles_on_the_last_seek() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    // A scrub bar dragged back and forth: 30 seeks, 10 ms apart, all over the film.
    let mut rng = Rng::new(7);
    for _ in 0..30 {
        let to = Us::from_ms(rng.below(18_000) as i64);
        r.p().seek(to, SeekMode::Keyframe);
        std::thread::sleep(Duration::from_millis(10));
    }
    let to = Us::from_ms(15_200);
    let before = r.world.lock().unwrap().shown.len();
    let t = Instant::now();
    r.p().seek(to, SeekMode::Exact);
    r.wait(4.0, "frames after the last seek", |r| {
        r.shown_from(to) >= 12
    });
    eprintln!("core-engine settle after a scrub burst: {:?}", t.elapsed());
    assert!(
        t.elapsed() < Duration::from_millis(1500),
        "{:?}",
        t.elapsed()
    );
    let first = first_shown_after(&r, before).unwrap();
    assert!(first >= to - Us::from_ms(42), "first frame {first}");
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    // One connection did it all.
    assert_eq!(srv.stats().connections, 1);
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn unused_tracks_never_cross_the_wire() {
    let lib = Library::new();
    // English AC-3 and French AAC: the player wants English.
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "frames", |r| r.shown_from(Us::ZERO) >= 24);
    assert_eq!(r.opened().audio, Some(1));
    // Let the loader read the whole film ahead.
    std::thread::sleep(Duration::from_millis(300));
    let s = srv.stats();
    assert!(s.by_track.get(&0).is_some_and(|t| t.0 > 400), "{s:?}");
    assert!(s.by_track.get(&1).is_some_and(|t| t.0 > 400), "{s:?}");
    assert_eq!(s.by_track.get(&2), None, "the French track was sent: {s:?}");

    // Switching sound asks for the other track, and only from then on.
    r.p().select_audio(2);
    r.wait(5.0, "French sound", |_| {
        srv.stats().by_track.get(&2).is_some_and(|t| t.0 > 50)
    });
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn select_filters_on_the_server() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    d.select(&[1]);
    assert_eq!(d.seek(Us::ZERO).unwrap(), Us::from_ms(5));
    let mut n = 0;
    loop {
        match d.read() {
            Ok(p) => {
                assert_eq!(p.track, 1);
                n += 1;
            }
            Err(Error::Eof) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(n > 500, "{n} packets");
    drop(d);
    let s = srv.stats();
    assert_eq!(s.by_track.keys().copied().collect::<Vec<_>>(), vec![1]);
}

#[test]
#[ignore = "slow soak"]
fn sidecar_sound_plays_as_a_track_of_the_film() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    // A compatibility track beside the film, in its own file.
    lib.add(
        "clip.mp4",
        "Movies/A Film (2024)/A Film (2024).mc.fr.stereo.mp4",
    );
    let srv = lib.serve();
    let opts = Options {
        prefs: Prefs {
            audio_languages: vec!["fr".into()],
            ..Prefs::default()
        },
        ..Options::default()
    };
    let mut r = start(&srv.url(FILM), opts);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let o = r.opened();
    let side = o
        .tracks
        .iter()
        .find(|t| t.id == 4)
        .expect("the sidecar track");
    assert_eq!(
        (side.language.as_str(), side.name.as_str()),
        ("fr", "fr.stereo")
    );
    assert_eq!(o.audio, Some(4));
    r.wait(5.0, "two seconds heard", |r| {
        r.last_heard() > Us::from_secs(2)
    });
    let s = srv.stats();
    assert!(s.by_track.get(&4).is_some_and(|t| t.0 > 50), "{s:?}");
    assert_eq!(s.by_track.get(&1), None, "the film's own sound was sent");
    // And after a seek, sound from the sidecar again, in step with the picture.
    let to = Us::from_secs(11);
    r.p().seek(to, SeekMode::Exact);
    r.wait(5.0, "frames after the seek", |r| r.shown_from(to) >= 24);
    let w = r.world.lock().unwrap();
    let sync = worst_sync(&w, to, to + Us::from_secs(1));
    assert!(sync.is_some_and(|s| s < Us::from_ms(60)), "sync {sync:?}");
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn recovers_when_the_network_drops() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    // Little held anywhere: the stream has to be picked up again after each drop.
    let mut opts = lean();
    opts.http.read_ahead = 0;
    let mut r = start(&srv.url(FILM), opts);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "two seconds in", |r| {
        r.p().snapshot().position > Us::from_secs(2)
    });
    for _ in 0..3 {
        srv.drop_connections();
        std::thread::sleep(Duration::from_millis(700));
    }
    r.wait(10.0, "playing on after the drops", |r| {
        r.shown_from(Us::from_secs(5)) >= 24
    });
    // A seek past what is loaded needs the server again.
    srv.drop_connections();
    let to = Us::from_secs(14);
    r.p().seek(to, SeekMode::Exact);
    r.wait(10.0, "frames after the seek", |r| r.shown_from(to) >= 24);
    assert!(r.p().snapshot().stats.reconnects >= 1);
    assert!(srv.stats().connections >= 2, "{:?}", srv.stats());
    // Nothing shown twice or out of order through the reconnects, up to the seek.
    let w = r.world.lock().unwrap();
    let pts: Vec<Us> = w.shown.iter().map(|s| s.0).filter(|p| *p < to).collect();
    assert!(pts.windows(2).all(|p| p[0] < p[1]), "pictures out of order");
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_reconnect_picks_up_the_same_packets() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let all = |d: &mut CoreStreamDemuxer| {
        let mut v = Vec::new();
        loop {
            match d.read() {
                Ok(p) => v.push(p),
                Err(Error::Eof) => return v,
                Err(e) => panic!("{e}"),
            }
        }
    };
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    d.seek(Us::from_secs(6)).unwrap();
    let clean = all(&mut d);
    d.seek(Us::from_secs(6)).unwrap();
    let head: Vec<_> = (0..40).map(|_| d.read().unwrap()).collect();
    srv.drop_connections();
    // What was queued still comes out; then the break shows as a network error.
    let mut got = head;
    let e = loop {
        match d.read() {
            Ok(p) => got.push(p),
            Err(e) => break e,
        }
    };
    assert!(e.is_transient(), "{e}");
    // Seeking again reconnects (as the loader does after a network error).
    assert_eq!(d.seek(Us::from_secs(6)).unwrap(), Us::from_ms(4_005));
    assert_eq!(all(&mut d), clean);
    assert_eq!(d.handle().stats().reconnects, 1);
    assert!(!got.is_empty() && clean.starts_with(&got));
}

#[test]
#[ignore = "slow soak"]
fn a_wrong_key_is_refused() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve_with(|c| c.token = Some("made-up-token".into()));
    let with = |auth: Option<&str>| HttpOptions {
        headers: auth
            .map(|a| vec![("Authorization".to_string(), a.to_string())])
            .unwrap_or_default(),
        ..HttpOptions::default()
    };
    let t = Instant::now();
    for bad in [None, Some("Bearer wrong"), Some("made-up-token")] {
        match CoreStreamDemuxer::open(&srv.url(FILM), with(bad)) {
            Err(Error::Refused(_)) => {}
            Err(e) => panic!("{bad:?}: {e}"),
            Ok(_) => panic!("{bad:?} was let in"),
        }
    }
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "refusals are not retried"
    );
    assert!(CoreStreamDemuxer::open(&srv.url(FILM), with(Some("Bearer made-up-token"))).is_ok());
    assert_eq!(srv.stats().refused, 3);

    // The player says so and stops.
    let mut r = start(&srv.url(FILM), Options::default());
    r.wait(5.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert!(r.errors().iter().any(|e| e.contains("not allowed")));
    r.close();
    let opts = Options {
        http: with(Some("Bearer made-up-token")),
        ..Options::default()
    };
    let mut r = start(&srv.url(FILM), opts);
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn paths_outside_the_library_are_refused() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    // A real film just outside the library.
    std::fs::copy(data("clip.mkv"), lib.dir.join("outside.mkv")).unwrap();
    let srv = lib.serve();
    let base = format!("core://{}", srv.addr());
    for path in [
        "/../outside.mkv",
        "/%2E%2E/outside.mkv",
        "/Movies/../../outside.mkv",
        "/Movies/%2e%2e%2f%2e%2e%2foutside.mkv",
        "/missing.mkv",
        "/Movies",
    ] {
        match CoreStreamDemuxer::open(&format!("{base}{path}"), HttpOptions::default()) {
            Err(Error::Refused(_)) => {}
            Err(e) => panic!("{path}: {e}"),
            Ok(_) => panic!("{path} was served"),
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(lib.dir.join("outside.mkv"), lib.root.join("link.mkv")).unwrap();
        assert!(matches!(
            CoreStreamDemuxer::open(&format!("{base}/link.mkv"), HttpOptions::default()),
            Err(Error::Refused(_))
        ));
    }
    assert_eq!(srv.stats().by_track.len(), 0);
}

#[test]
#[ignore = "slow soak"]
fn a_second_open_is_served_warm() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let film = lib.root.join(FILM);
    let first_pos = coreplayer::container::open(
        coreplayer::io::open(film.to_str().unwrap(), HttpOptions::default()).unwrap(),
    )
    .unwrap()
    .read()
    .unwrap()
    .pos;
    let t = Instant::now();
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let cold = t.elapsed();
    // Used, then handed back: sought and filtered.
    d.select(&[1]);
    d.seek(Us::from_secs(9)).unwrap();
    d.read().unwrap();
    drop(d);
    // The server hands the film back when it sees the connection close.
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let warm = t.elapsed();
    eprintln!("open: cold {cold:?}, warm {warm:?}");
    let s = srv.stats();
    assert_eq!(
        (s.opens_cold, s.opens_hot, s.opens_forked),
        (1, 1, 0),
        "{s:?}"
    );
    assert_eq!(srv.cached_films(), 1);
    // A film handed back starts again at the very first packet, with every track.
    let p = d.read().unwrap();
    assert_eq!((p.pos, p.track), (first_pos, 0));
}

#[test]
#[ignore = "slow soak"]
fn closing_never_waits_on_a_silent_server() {
    // Takes the connection and never says a word.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("core://{}/x.mkv", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let held: Vec<_> = l.incoming().take(4).collect();
        std::thread::sleep(Duration::from_secs(30));
        drop(held);
    });
    let mut r = start(&url, Options::default());
    std::thread::sleep(Duration::from_millis(300));
    let took = r.close();
    assert!(took < Duration::from_millis(300), "{took:?}");
}

#[test]
#[ignore = "slow soak"]
fn no_server_fails_after_retrying() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("core://{}/x.mkv", l.local_addr().unwrap());
    drop(l);
    let t = Instant::now();
    let e = CoreStreamDemuxer::open(&url, HttpOptions::default())
        .err()
        .unwrap();
    assert!(e.is_transient(), "{e}");
    assert!(t.elapsed() >= Duration::from_secs(7), "{:?}", t.elapsed());
}

/// The tightest window the server allows: every few packets wait for the player's ACK.
fn tight(c: &mut core_engine::Config) {
    let floor = coreplayer::stream::proto::WINDOW_FLOOR;
    c.window = core_engine::flow::Window {
        min: floor,
        max: floor,
    };
}

fn every_packet(d: &mut dyn Demuxer) -> Vec<coreplayer::media::Packet> {
    let mut v = Vec::new();
    loop {
        match d.read() {
            Ok(p) => v.push(p),
            Err(Error::Eof) => return v,
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
#[ignore = "slow soak"]
fn the_client_acks_its_way_through_a_tight_window() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve_with(tight);
    let film = lib.root.join(FILM);
    let mut file = coreplayer::container::open(
        coreplayer::io::open(film.to_str().unwrap(), HttpOptions::default()).unwrap(),
    )
    .unwrap();
    let want = every_packet(file.as_mut());
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    assert!(every_packet(&mut d) == want);
    // Again after seeks back and forth, on the same connection.
    for to in [12_000, 3_000, 17_000, 0] {
        d.seek(Us::from_ms(to)).unwrap();
    }
    assert!(every_packet(&mut d) == want);
    // ACKs kept up, and never more than a window (and a packet) was in flight.
    let s = srv.stats();
    let floor = coreplayer::stream::proto::WINDOW_FLOOR;
    assert!(s.max_in_flight <= 2 * floor, "{s:?}");
    assert_eq!(s.connections, 1);
}

#[test]
#[ignore = "slow soak"]
fn a_full_queue_holds_the_server_back_by_one_window() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve_with(tight);
    // The smallest queue the client keeps: the reader stops when it's full, ACKs stop,
    // and the server must stop too instead of filling the network's buffers.
    let opts = HttpOptions {
        read_ahead: 0,
        ..HttpOptions::default()
    };
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), opts).unwrap();
    d.seek(Us::ZERO).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let held = srv.stats().bytes_out;
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(srv.stats().bytes_out, held, "the server kept sending");
    // queue (64 KB) + reader's buffer + one window and a packet: far from the whole film.
    assert!(
        held < 600 << 10,
        "{held} bytes sent to a client that isn't reading"
    );
    // Reading again picks it all up.
    let n = every_packet(&mut d).len();
    assert!(n > 500, "{n}");
}

#[test]
#[ignore = "slow soak"]
fn rapid_scrubbing_under_a_tight_window_settles() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve_with(tight);
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    let mut rng = Rng::new(11);
    for _ in 0..40 {
        let to = Us::from_ms(rng.below(19_000) as i64);
        r.p().seek(to, SeekMode::Keyframe);
        std::thread::sleep(Duration::from_millis(5));
    }
    let to = Us::from_ms(14_600);
    r.p().seek(to, SeekMode::Exact);
    r.wait(4.0, "frames after the last seek", |r| {
        r.shown_from(to) >= 12
    });
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    assert_eq!(srv.stats().connections, 1);
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_reconnect_starts_a_fresh_window() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve_with(tight);
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    d.seek(Us::ZERO).unwrap();
    for _ in 0..50 {
        d.read().unwrap();
    }
    srv.drop_connections();
    while d.read().is_ok() {}
    // The new connection owes nothing for bytes the old one never acknowledged.
    d.seek(Us::from_secs(4)).unwrap();
    assert!(every_packet(&mut d).len() > 300);
    assert_eq!(d.handle().stats().reconnects, 1);
}

#[test]
#[ignore = "slow soak"]
fn a_second_viewer_gets_a_fork_and_reads_nothing_to_open() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut a = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    // While the first holds its copy, a second viewer (or a reconnect) opens the film.
    let mut b = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let s = srv.stats();
    assert_eq!(
        (s.opens_cold, s.opens_forked, s.opens_hot),
        (1, 1, 0),
        "{s:?}"
    );
    assert_eq!(a.info(), b.info());
    assert_eq!(a.keyframes(), b.keyframes());
    let pa = every_packet(&mut a);
    assert!(every_packet(&mut b) == pa);
}

#[test]
#[ignore = "slow soak"]
fn warming_a_film_makes_its_first_open_quick() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    srv.warm(FILM).unwrap();
    srv.warm(FILM).unwrap(); // twice is the same as once
    assert_eq!(srv.cached_films(), 1);
    assert!(matches!(srv.warm("../outside.mkv"), Err(Error::Refused(_))));
    assert!(matches!(
        srv.warm("Movies/missing.mkv"),
        Err(Error::Refused(_))
    ));
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let s = srv.stats();
    assert_eq!((s.opens_cold, s.opens_forked), (0, 1), "{s:?}");
    assert!(every_packet(&mut d).len() > 500);
}

#[test]
#[ignore = "slow soak"]
fn a_changed_file_is_parsed_again() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    srv.warm(FILM).unwrap();
    // The file is replaced (a better copy downloaded): the cached parse must not be used.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::copy(data("dual.mkv"), lib.root.join(FILM)).unwrap();
    let d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    assert_eq!(d.info().tracks.len(), 3);
    let s = srv.stats();
    assert_eq!((s.opens_cold, s.opens_forked), (1, 0), "{s:?}");
    assert_eq!(srv.cached_films(), 1);
}
