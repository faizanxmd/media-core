//! Skipping and exact seeks over `core://`: the server thins an exact seek's pre-roll, the
//! player still lands on the very frame, never plays from a thinned pre-roll, and a skip the
//! buffer holds never asks the server.

use crate::common;
use crate::util;

use common::*;
use playback::player::{Options, Phase, SeekMode};
use playback::source::CoreStreamDemuxer;
use shared::bytes::HttpOptions;
use shared::codec::RefCheck;
use shared::container::Demuxer;
use shared::media::{Kind, MediaInfo, Packet};
use shared::protocol::{self, ClientMsg, ServerMsg};
use shared::Us;
use std::io::{Read, Write};
use std::net::TcpStream;
use util::*;

/// Keyframes of the test clip: every 2 s from 0.005 s.
fn keyframe_before(t: Us) -> Us {
    let k = (t.0 - 5_000).div_euclid(2_000_000).max(0);
    Us(k * 2_000_000 + 5_000)
}

/// What one request brings back: every packet until the picture is well past `until`.
fn fetch(
    srv: &server::Handle,
    msg: impl Fn(u64) -> ClientMsg,
    until: Us,
) -> (MediaInfo, u32, Vec<Packet>) {
    let mut s = TcpStream::connect(srv.addr()).unwrap();
    s.set_nodelay(true).unwrap();
    let mut out = protocol::MAGIC.to_vec();
    protocol::write_client(
        &mut out,
        &ClientMsg::Open {
            path: FILM.into(),
            auth: String::new(),
            attempt: String::new(),
        },
    )
    .unwrap();
    protocol::write_client(&mut out, &msg(1)).unwrap();
    s.write_all(&out).unwrap();
    let mut magic = [0u8; 4];
    s.read_exact(&mut magic).unwrap();
    let (info, features) = match protocol::read_server(&mut s).unwrap().0 {
        ServerMsg::Manifest { info, features, .. } => (info, features),
        m => panic!("expected a manifest, got {m:?}"),
    };
    let video = info.of_kind(Kind::Video).next().unwrap().id;
    let (mut received, mut acked) = (0u64, 0u64);
    let mut got = Vec::new();
    loop {
        let (m, n) = protocol::read_server(&mut s).unwrap();
        received += n as u64;
        if received - acked >= protocol::ACK_EVERY {
            acked = received;
            let mut a = Vec::new();
            protocol::write_client(&mut a, &ClientMsg::Ack { received }).unwrap();
            s.write_all(&a).unwrap();
        }
        match m {
            ServerMsg::SeekOk { .. } => {}
            ServerMsg::Packet { packet, .. } => {
                let done = packet.track == video && packet.pts >= until;
                got.push(packet);
                if done {
                    break;
                }
            }
            ServerMsg::Eof { .. } => break,
            m => panic!("unexpected {m:?}"),
        }
    }
    // The sender publishes the last batch of counters before releasing its
    // playback guard. Reading the target packet alone does not synchronize it.
    drop(s);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while srv.app().activity.is_playing() {
        assert!(std::time::Instant::now() < deadline, "stream did not close");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    (info, features, got)
}

#[test]
fn an_exact_seek_thins_only_unreferenced_pictures_before_its_target() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let to = Us::from_ms(9_500); // mid-GOP: the keyframe is at 8.005 s
    let until = Us::from_secs(12);
    let (info, features, plain) = fetch(&srv, |gen| ClientMsg::Seek { gen, to }, until);
    assert_eq!(
        features & protocol::FEATURE_SEEK_EXACT,
        protocol::FEATURE_SEEK_EXACT
    );
    assert_eq!(srv.stats().thinned, 0, "a plain seek thins nothing");
    let (_, _, exact) = fetch(&srv, |gen| ClientMsg::SeekExact { gen, to }, until);

    let vt = info.of_kind(Kind::Video).next().unwrap();
    let (check, len) = RefCheck::for_track(vt).unwrap();
    let key = |p: &Packet| (p.track, p.pts, p.data.len());
    let bytes = |v: &[Packet]| v.iter().map(|p| p.data.len()).sum::<usize>();
    // The same packets less some: every one left out is a picture before the target that
    // nothing refers to (no keyframe, no reference picture, no sound, no subtitle).
    let mut left_out = Vec::new();
    let mut e = exact.iter().peekable();
    for p in &plain {
        if e.peek()
            .is_some_and(|q| key(q) == key(p) && q.data == p.data)
        {
            e.next();
        } else {
            left_out.push(p);
        }
    }
    assert!(e.next().is_none(), "the exact seek sent something extra");
    assert!(!left_out.is_empty(), "nothing was thinned");
    for p in &left_out {
        assert_eq!(p.track, vt.id, "only pictures are thinned");
        assert!(!p.key && p.pts < to, "{} key {}", p.pts, p.key);
        assert!(
            check.droppable_packet(&p.data, len),
            "a reference picture at {}",
            p.pts
        );
    }
    // From the target on, everything.
    let from = |v: &[Packet]| {
        v.iter()
            .filter(|p| p.pts >= to)
            .map(|p| (key(p), p.data.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(from(&plain), from(&exact));
    let s = srv.stats();
    assert_eq!(s.thinned, left_out.len() as u64, "{s:?}");
    assert!(bytes(&exact) < bytes(&plain));
    eprintln!(
        "exact seek to {to}: {} of {} packets, {} of {} bytes",
        exact.len(),
        plain.len(),
        bytes(&exact),
        bytes(&plain)
    );
}

#[test]
fn the_demuxer_says_what_was_thinned() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut net = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let to = Us::from_ms(9_500);
    assert_eq!(net.seek_exact(to).unwrap(), (keyframe_before(to), Some(to)));
    // On a keyframe there is nothing before the target to thin.
    let kf = keyframe_before(to);
    assert_eq!(net.seek_exact(kf).unwrap(), (kf, None));
    // A plain seek is as it always was.
    assert_eq!(net.seek(to).unwrap(), kf);
}

/// A little loaded ahead (seeks go to the server), and a long history (skips back stay home).
fn lean() -> Options {
    Options {
        buffer_ahead: Us::from_secs(2),
        history: Us::from_secs(30),
        start_after: Us::from_ms(300),
        resume_after: Us::from_ms(600),
        ..Options::default()
    }
}

#[test]
fn an_exact_seek_lands_on_its_frame_and_its_thinned_preroll_is_never_played() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "some pictures", |r| r.shown_from(Us::ZERO) >= 12);

    // Far outside what is loaded: from the server, thinned.
    let to = Us::from_ms(15_500);
    let kf = keyframe_before(to);
    let shown = r.world.lock().unwrap().shown.len();
    r.p().seek(to, SeekMode::Exact);
    r.wait(5.0, "frames from the target", |r| r.shown_from(to) >= 24);
    let first = r.world.lock().unwrap().shown[shown..][0].0;
    assert!(first >= to - Us::from_ms(42), "first picture {first}");
    assert!(srv.stats().thinned > 0, "{:?}", srv.stats());
    assert_eq!(r.shown_between(kf, to - Us::from_ms(42)), 0);

    // Back to the target itself: the buffer holds it whole from there.
    let seeks = srv.stats().seeks;
    r.p().seek(to + Us::from_ms(100), SeekMode::Exact);
    r.wait(5.0, "ready again", |r| {
        r.phase() == Some(Phase::Ready) && r.p().snapshot().position > to + Us::from_ms(300)
    });
    assert_eq!(
        srv.stats().seeks,
        seeks,
        "a seek past the thinned part went to the server"
    );

    // Into the thinned pre-roll: played from there it would stutter, so the server sends it
    // again, whole.
    r.p().seek(kf + Us::from_ms(500), SeekMode::Keyframe);
    // Every picture of it, 24 a second: thinned, a third of them would be missing.
    r.wait(5.0, "the whole pre-roll played", |r| {
        r.shown_between(kf, to - Us::from_ms(42)) >= 34
    });
    assert_eq!(srv.stats().seeks, seeks + 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn a_skip_the_buffer_holds_lands_on_a_keyframe_without_asking_the_server() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), Options::default());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    // The whole (20 s) film is loaded soon.
    r.wait(5.0, "all loaded", |r| {
        r.p().snapshot().buffered >= Us::from_secs(19)
    });
    let at = r.p().snapshot().position;
    let seeks = srv.stats().seeks;
    let shown = r.world.lock().unwrap().shown.len();
    r.p().skip(Us::from_secs(10));
    r.wait(5.0, "playing after the skip", |r| {
        r.shown_from(at + Us::from_secs(6)) >= 12
    });
    assert_eq!(srv.stats().seeks, seeks, "the skip went to the server");
    let first = r.world.lock().unwrap().shown[shown..]
        .iter()
        .map(|s| s.0)
        .find(|&p| p > at + Us::from_secs(3))
        .unwrap();
    let keyframes = r.opened().keyframes;
    assert!(
        keyframes.contains(&first),
        "landed on {first}, not a keyframe"
    );
    assert!(
        first >= at + Us::from_secs(6) && first <= at + Us::from_secs(14),
        "landed on {first} from {at}"
    );

    // And back.
    let at = r.p().snapshot().position;
    r.p().skip(Us::from_secs(-10));
    r.wait(5.0, "back", |r| {
        let p = r.p().snapshot().position;
        r.phase() == Some(Phase::Ready) && p < at - Us::from_secs(4)
    });
    assert_eq!(srv.stats().seeks, seeks, "the skip back went to the server");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

/// Replay the same packets with and without the server's optional cache-miss
/// byte. Stop after the first second, above start_after but below resume_after.
#[test]
fn a_confirmed_cache_miss_holds_motion_but_not_the_first_picture() {
    use std::net::TcpListener;
    use std::time::Duration;
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let (info, _, packets) = fetch(
        &srv,
        |gen| ClientMsg::Seek { gen, to: Us::ZERO },
        Us::from_secs(4),
    );
    for cache_miss in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut r = start(
            &format!("core://{}/film", listener.local_addr().unwrap()),
            Options::default(),
        );
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut magic = [0; 4];
        socket.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, protocol::MAGIC);
        assert!(matches!(
            protocol::read_client(&mut socket).unwrap(),
            ClientMsg::Open { .. }
        ));
        socket.write_all(protocol::MAGIC).unwrap();
        protocol::write_server(
            &mut socket,
            &ServerMsg::Manifest {
                info: info.clone(),
                keyframes: vec![],
                features: 0,
            },
        )
        .unwrap();
        let gen = loop {
            match protocol::read_client(&mut socket).unwrap() {
                ClientMsg::Seek { gen, .. } => break gen,
                ClientMsg::Select { .. } => continue,
                msg => panic!("unexpected {msg:?}"),
            }
        };
        protocol::write_server(
            &mut socket,
            &ServerMsg::SeekOk {
                gen,
                keyframe: Us::ZERO,
                cache_miss,
            },
        )
        .unwrap();
        let split = packets
            .iter()
            .position(|p| p.pts > Us::from_ms(1500))
            .unwrap();
        for p in &packets[..split] {
            protocol::write_packet(&mut socket, gen, p).unwrap();
        }
        r.wait(5.0, "first picture", |r| r.first_frame());
        if cache_miss {
            r.wait(5.0, "initial buffer", |r| {
                r.p().snapshot().stats.buffer_ahead_ms >= 1000
            });
            assert_eq!(r.phase(), Some(Phase::Buffering));
            for p in &packets[split..] {
                protocol::write_packet(&mut socket, gen, p).unwrap();
            }
        }
        r.wait(5.0, "motion", |r| r.shown_from(Us::ZERO) >= 3);
        assert!(r.errors().is_empty());
        r.close();
    }
}

/// A thumbnail drag's place goes to a server that lists `FEATURE_SCRUB_HINT`, and only to
/// one, as a hint: no seek, no scrub, and the player stays where it was, paused.
#[test]
fn scrub_hints_reach_only_a_server_that_takes_them_and_move_nothing() {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let (info, _, packets) = fetch(
        &srv,
        |gen| ClientMsg::Seek { gen, to: Us::ZERO },
        Us::from_secs(4),
    );
    for features in [0, protocol::FEATURE_SCRUB_HINT] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut r = start(
            &format!("core://{}/film", listener.local_addr().unwrap()),
            Options::default(),
        );
        let (mut socket, _) = listener.accept().unwrap();
        let mut magic = [0; 4];
        socket.read_exact(&mut magic).unwrap();
        assert!(matches!(
            protocol::read_client(&mut socket).unwrap(),
            ClientMsg::Open { .. }
        ));
        socket.write_all(protocol::MAGIC).unwrap();
        protocol::write_server(
            &mut socket,
            &ServerMsg::Manifest {
                info: info.clone(),
                keyframes: vec![],
                features,
            },
        )
        .unwrap();
        // Everything the player sends from here, in order.
        let (tx, heard) = mpsc::channel();
        let mut rd = socket.try_clone().unwrap();
        std::thread::spawn(move || {
            while let Ok(m) = protocol::read_client(&mut rd) {
                if tx.send(m).is_err() {
                    break;
                }
            }
        });
        let gen = loop {
            match heard.recv_timeout(Duration::from_secs(5)).unwrap() {
                ClientMsg::Seek { gen, .. } => break gen,
                _ => continue,
            }
        };
        protocol::write_server(
            &mut socket,
            &ServerMsg::SeekOk {
                gen,
                keyframe: Us::ZERO,
                cache_miss: false,
            },
        )
        .unwrap();
        for p in &packets {
            protocol::write_packet(&mut socket, gen, p).unwrap();
        }
        r.wait(5.0, "first picture", |r| r.first_frame());
        r.p().pause();
        r.wait(5.0, "paused", |r| !r.p().snapshot().playing);
        let at = r.p().snapshot().position;
        for s in [3, 5, 7] {
            r.p().scrub_hint(Us::from_secs(s));
        }
        // What came: hints (when taken), acknowledgements, nothing that moves the stream.
        let mut hints = Vec::new();
        while let Ok(m) = heard.recv_timeout(Duration::from_millis(600)) {
            match m {
                ClientMsg::ScrubHint { to } => hints.push(to),
                ClientMsg::Ack { .. } => {}
                m => panic!("features {features}: unexpected {m:?}"),
            }
        }
        if features == 0 {
            assert!(hints.is_empty(), "{hints:?}");
        } else {
            // Straight from the player, even with its loader waiting on a quiet stream.
            assert_eq!(hints, [3, 5, 7].map(Us::from_secs), "{hints:?}");
        }
        let snap = r.p().snapshot();
        assert_eq!(snap.position, at, "features {features}");
        assert!(!snap.playing && !snap.scrubbing);
        assert!(r.errors().is_empty(), "{:?}", r.errors());
        r.close();
    }
}
