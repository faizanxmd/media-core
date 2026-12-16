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

/// A file swapped on the server between connections for one of the same length and track
/// count (the same film remuxed with its tracks in another order) is not taken for it.
#[test]
fn a_reconnect_to_a_swapped_file_fails() {
    let _one_at_a_time = ffmpeg_lock();
    let ffmpeg = std::env::var("CORE_ENGINE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let swapped = lib.root.join("swapped.mkv");
    let made = std::process::Command::new(&ffmpeg)
        .args(["-v", "error", "-y", "-i"])
        .arg(data("clip.mkv"))
        .args([
            "-map", "0:1", "-map", "0:0", "-map", "0:2", "-map", "0:3", "-c", "copy",
        ])
        .arg(&swapped)
        .stdin(std::process::Stdio::null())
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("no ffmpeg here: skipped");
        return;
    }
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let before = d.info().clone();
    d.seek(Us::from_secs(2)).unwrap();
    d.read().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    std::fs::rename(&swapped, lib.root.join(FILM)).unwrap();
    // What the old check looked at is the same.
    let other = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    assert_eq!(other.info().tracks.len(), before.tracks.len());
    assert_eq!(other.info().duration, before.duration);
    assert_ne!(other.info().tracks[0].kind, before.tracks[0].kind);
    drop(other);
    // The connection drops; seeking again (as the loader does) reconnects, and is refused.
    srv.drop_connections();
    let until = Instant::now() + Duration::from_secs(5);
    let e = loop {
        assert!(Instant::now() < until, "never reconnected");
        match d.seek(Us::from_secs(2)) {
            Err(e) if !e.is_transient() => break e,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(e.to_string().contains("the file changed"), "{e}");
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

/// Every packet of `tracks` from `to` on, read from the file itself.
fn file_packets(film: &std::path::Path, tracks: &[u32], to: Us) -> Vec<coreplayer::media::Packet> {
    let mut f = coreplayer::container::open(
        coreplayer::io::open(film.to_str().unwrap(), HttpOptions::default()).unwrap(),
    )
    .unwrap();
    f.select(tracks);
    f.seek(to).unwrap();
    every_packet(f.as_mut())
}

/// A sound switch over `core://`: the new sound alone from the switch, then every track again
/// from the first packet past what was read, none lost and none twice.
#[test]
fn a_reread_sends_the_new_sound_alone_then_carries_on() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let film = lib.root.join(FILM);
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    assert!(d.can_reread());
    // Playing with the English sound: the picture read to 9 s.
    d.select(&[0, 1]);
    d.seek(Us::ZERO).unwrap();
    let mut after = 0u64;
    loop {
        let p = d.read().unwrap();
        after = after.max(p.pos);
        if p.track == 0 && p.pts >= Us::from_secs(9) {
            break;
        }
    }
    // French from 4 s (where the film is), the picture as it was.
    d.select(&[0, 2]);
    let kf = d.reread(Us::from_secs(4), &[2], after).unwrap();
    let got = every_packet(&mut d);
    // First the new sound alone, up to where the player had read.
    let first_late = got.iter().position(|p| p.pos > after).unwrap();
    assert!(first_late > 0);
    assert!(got[..first_late]
        .iter()
        .all(|p| p.track == 2 && p.pos <= after));
    assert!(got[first_late..].iter().all(|p| p.pos > after));
    // Every track exactly as the file has it, each in its order: the new sound from the
    // keyframe, the picture from where it was read; nothing lost, nothing twice.
    let want = file_packets(&film, &[0, 2], kf);
    for track in [0, 2] {
        let mine: Vec<_> = got.iter().filter(|p| p.track == track).collect();
        let file: Vec<_> = want
            .iter()
            .filter(|p| p.track == track && (track == 2 || p.pos > after))
            .collect();
        assert!(!mine.is_empty());
        assert!(
            mine == file,
            "track {track}: {} packets, the file {}",
            mine.len(),
            file.len()
        );
    }
    // What the client had queued, or was still on its way, wasn't sent again: each picture
    // crossed the wire once.
    let pictures = file_packets(&film, &[0], Us::MIN).len() as u64;
    let sent = srv.stats().by_track.get(&0).map_or(0, |t| t.0);
    assert!(sent <= pictures, "{sent} pictures sent of {pictures}");
    assert_eq!(srv.stats().connections, 1);
}

/// The worst gap between two pictures shown one after the other from `from` to `to`, by
/// screen time; and whether their times only ever went forward.
fn pacing(w: &coreplayer::sim::World, from: Us, to: Us) -> (Duration, bool) {
    let shown: Vec<_> = w
        .shown
        .iter()
        .filter(|(p, _)| (from..to).contains(p))
        .copied()
        .collect();
    let gap = shown
        .windows(2)
        .map(|w| Duration::from_nanos((w[1].1 - w[0].1).max(0) as u64))
        .max()
        .unwrap_or_default();
    (gap, shown.windows(2).all(|w| w[1].0 > w[0].0))
}

/// Switching sound over `core://` leaves the picture alone: its decoder is never flushed, it
/// plays on without a gap, the new sound comes in step with it, and no picture is sent twice.
#[test]
fn switching_sound_keeps_the_picture_playing() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(r.opened().audio, Some(1));
    r.wait(6.0, "3 s in", |r| r.last_heard() > Us::from_secs(3));
    let flushes = r.world.lock().unwrap().decoder_flushes;
    let at = r.p().snapshot().position;
    r.p().select_audio(2);
    r.wait(5.0, "French sound", |_| {
        srv.stats().by_track.get(&2).is_some_and(|t| t.0 > 40)
    });
    r.wait(6.0, "3 s more", |r| r.last_heard() > at + Us::from_secs(3));
    // And back to English, a little later.
    let back = r.p().snapshot().position;
    r.p().select_audio(1);
    r.wait(6.0, "3 s more", |r| {
        r.last_heard() > back + Us::from_secs(3)
    });
    let s = r.p().snapshot();
    assert_eq!(s.stats.seamless_audio_switches, 2, "{:?}", s.stats);
    assert_eq!(s.phase, Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    {
        let w = r.world.lock().unwrap();
        assert_eq!(
            w.decoder_flushes, flushes,
            "the picture's decoder was flushed"
        );
        // 24 fps: never a picture held for more than about two frames.
        let (gap, forward) = pacing(&w, at - Us::from_secs(1), back + Us::from_secs(2));
        assert!(gap < Duration::from_millis(100), "picture held {gap:?}");
        assert!(forward, "a picture shown again");
        // In step: once the new sound has joined, picture and sound within a frame or so.
        for t in [at, back] {
            let worst = worst_sync(&w, t + Us::from_ms(800), t + Us::from_secs(2)).unwrap();
            assert!(worst < Us::from_ms(45), "out of step by {worst} after {t}");
        }
    }
    // No picture crossed the wire twice: the server sent each one once.
    let film = lib.root.join(FILM);
    let pictures = file_packets(&film, &[0], Us::MIN).len() as u64;
    let sent = srv.stats().by_track.get(&0).map_or(0, |t| t.0);
    assert!(sent <= pictures, "{sent} pictures sent of {pictures}");
    assert_eq!(srv.stats().connections, 1);
    r.close();
}

/// A local file can't send the new sound alone: switching is the seek it always was.
#[test]
fn switching_sound_in_a_file_still_seeks() {
    let mut r = start(data("dual.mkv").to_str().unwrap(), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(6.0, "1 s in", |r| r.last_heard() > Us::from_secs(1));
    let at = r.p().snapshot().position;
    r.p().select_audio(2);
    r.wait(6.0, "sound again", |r| {
        r.last_heard() > at + Us::from_secs(1)
    });
    assert_eq!(r.p().snapshot().stats.seamless_audio_switches, 0);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

/// A second `reread` while the first still holds kept packets carries them on: the server
/// won't send them again, so every picture past the first switch still arrives, once, in order.
#[test]
fn a_nested_reread_keeps_the_kept_pictures() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let film = lib.root.join(FILM);
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    d.select(&[0, 1]);
    d.seek(Us::ZERO).unwrap();
    let mut after = 0u64;
    loop {
        let p = d.read().unwrap();
        after = after.max(p.pos);
        if p.track == 0 && p.pts >= Us::from_secs(6) {
            break;
        }
    }
    // Let the server queue packets past `after` into the client before switching.
    std::thread::sleep(Duration::from_millis(150));
    d.select(&[0, 2]);
    d.reread(Us::from_secs(2), &[2], after).unwrap();
    assert!(d.has_kept(), "expected kept video packets after reread");
    let kept = d.kept_bytes();
    assert!(kept > 0);

    // Straight back to the first sound: nothing kept is let go.
    d.select(&[0, 1]);
    let kf = d.reread(Us::from_secs(2), &[1], after).unwrap();
    assert!(d.kept_bytes() >= kept);

    let got = every_packet(&mut d);
    assert!(!d.has_kept());
    assert_eq!(d.kept_bytes(), 0);
    let want = file_packets(&film, &[0, 1], kf);
    for track in [0, 1] {
        let mine: Vec<_> = got.iter().filter(|p| p.track == track).collect();
        let file: Vec<_> = want
            .iter()
            .filter(|p| p.track == track && (track == 1 || p.pos > after))
            .collect();
        assert!(!mine.is_empty());
        assert!(
            mine == file,
            "track {track}: got {}, the file {}",
            mine.len(),
            file.len()
        );
    }
    let pictures = file_packets(&film, &[0], Us::MIN).len() as u64;
    let sent = srv.stats().by_track.get(&0).map_or(0, |t| t.0);
    assert!(sent <= pictures, "{sent} pictures sent of {pictures}");
}

/// Back-to-back audio switches while a seamless re-read is still catching up fall back
/// cleanly to a seek instead of losing buffered video packets.
#[test]
fn back_to_back_sound_switches_never_lose_pictures() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(r.opened().audio, Some(1));
    r.wait(6.0, "2 s in", |r| r.last_heard() > Us::from_secs(2));
    // Fire back-to-back switches faster than a re-read can catch up.
    r.p().select_audio(2);
    std::thread::sleep(Duration::from_millis(15));
    r.p().select_audio(1);
    std::thread::sleep(Duration::from_millis(15));
    r.p().select_audio(2);
    let at = r.p().snapshot().position;
    r.wait(8.0, "plays 3 s past rapid switches", |r| {
        r.last_heard() > at + Us::from_secs(3)
    });
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    let w = r.world.lock().unwrap();
    // After settling on track 2, video frames advance monotonically with no missing stretch.
    let shown: Vec<Us> = w
        .shown
        .iter()
        .map(|(pts, _)| *pts)
        .filter(|&p| p >= at + Us::from_secs(1) && p <= at + Us::from_secs(3))
        .collect();
    assert!(shown.len() >= 30, "too few frames shown: {}", shown.len());
    assert!(
        shown
            .windows(2)
            .all(|p| p[1] > p[0] && p[1] - p[0] < Us::from_ms(100)),
        "frame gap after rapid audio switches: {shown:?}"
    );
    drop(w);
    r.close();
}
