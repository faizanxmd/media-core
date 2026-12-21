//! Skipping and exact seeks over `core://`: the server thins an exact seek's pre-roll, the
//! player still lands on the very frame, never plays from a thinned pre-roll, and a skip the
//! buffer holds never asks the server.

use crate::common;
use crate::util;

use common::*;
use coreplayer::engine::{Options, Phase, SeekMode};
use coreplayer::media::{Kind, MediaInfo, Packet};
use coreplayer::stream::proto::{self, ClientMsg, ServerMsg};
use coreplayer::Us;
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
    srv: &core_engine::Handle,
    msg: impl Fn(u64) -> ClientMsg,
    until: Us,
) -> (MediaInfo, u32, Vec<Packet>) {
    let mut s = TcpStream::connect(srv.addr()).unwrap();
    s.set_nodelay(true).unwrap();
    let mut out = proto::MAGIC.to_vec();
    proto::write_client(
        &mut out,
        &ClientMsg::Open {
            path: FILM.into(),
            auth: String::new(),
            attempt: String::new(),
        },
    )
    .unwrap();
    proto::write_client(&mut out, &msg(1)).unwrap();
    s.write_all(&out).unwrap();
    let mut magic = [0u8; 4];
    s.read_exact(&mut magic).unwrap();
    let (info, features) = match proto::read_server(&mut s).unwrap().0 {
        ServerMsg::Manifest { info, features, .. } => (info, features),
        m => panic!("expected a manifest, got {m:?}"),
    };
    let video = info.of_kind(Kind::Video).next().unwrap().id;
    let (mut received, mut acked) = (0u64, 0u64);
    let mut got = Vec::new();
    loop {
        let (m, n) = proto::read_server(&mut s).unwrap();
        received += n as u64;
        if received - acked >= proto::ACK_EVERY {
            acked = received;
            let mut a = Vec::new();
            proto::write_client(&mut a, &ClientMsg::Ack { received }).unwrap();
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
        assert_eq!(&magic, proto::MAGIC);
        assert!(matches!(
            proto::read_client(&mut socket).unwrap(),
            ClientMsg::Open { .. }
        ));
        socket.write_all(proto::MAGIC).unwrap();
        proto::write_server(
            &mut socket,
            &ServerMsg::Manifest {
                info: info.clone(),
                keyframes: vec![],
                features: 0,
            },
        )
        .unwrap();
        let gen = loop {
            match proto::read_client(&mut socket).unwrap() {
                ClientMsg::Seek { gen, .. } => break gen,
                ClientMsg::Select { .. } => continue,
                msg => panic!("unexpected {msg:?}"),
            }
        };
        proto::write_server(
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
            proto::write_packet(&mut socket, gen, p).unwrap();
        }
        r.wait(5.0, "first picture", |r| r.first_frame());
        if cache_miss {
            r.wait(5.0, "initial buffer", |r| {
                r.p().snapshot().stats.buffer_ahead_ms >= 1000
            });
            assert_eq!(r.phase(), Some(Phase::Buffering));
            for p in &packets[split..] {
                proto::write_packet(&mut socket, gen, p).unwrap();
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
    for features in [0, proto::FEATURE_SCRUB_HINT] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut r = start(
            &format!("core://{}/film", listener.local_addr().unwrap()),
            Options::default(),
        );
        let (mut socket, _) = listener.accept().unwrap();
        let mut magic = [0; 4];
        socket.read_exact(&mut magic).unwrap();
        assert!(matches!(
            proto::read_client(&mut socket).unwrap(),
            ClientMsg::Open { .. }
        ));
        socket.write_all(proto::MAGIC).unwrap();
        proto::write_server(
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
            while let Ok(m) = proto::read_client(&mut rd) {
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
        proto::write_server(
            &mut socket,
            &ServerMsg::SeekOk {
                gen,
                keyframe: Us::ZERO,
                cache_miss: false,
            },
        )
        .unwrap();
        for p in &packets {
            proto::write_packet(&mut socket, gen, p).unwrap();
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
