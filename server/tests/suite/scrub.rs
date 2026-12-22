//! Live keyframe scrubbing over `core://`: on the wire, in the demuxer, and in the player.

use crate::common;
use crate::util;

use common::*;
use playback::player::{Options, Phase, SeekMode};
use playback::source::ProtocolDemuxer;
use shared::bytes::{FileSource, HttpOptions, Source};
use shared::container::{self, Demuxer};
use shared::media::{Kind, MediaInfo, Packet, TrackId};
use shared::protocol::{self, ClientMsg, ServerMsg};
use shared::{Error, Us};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use util::*;

/// Keyframes of the test clip: every 2 s from 0.005 s.
fn keyframe_before(t: Us) -> Us {
    let k = (t.0 - 5_000).div_euclid(2_000_000).max(0);
    Us(k * 2_000_000 + 5_000)
}

/// A bare protocol client: hello and manifest done.
struct Wire {
    s: TcpStream,
    info: MediaInfo,
    keyframes: Vec<Us>,
    features: u32,
}

impl Wire {
    fn open(srv: &server::Handle, path: &str) -> Wire {
        let mut s = TcpStream::connect(srv.addr()).unwrap();
        s.set_nodelay(true).unwrap();
        let mut out = protocol::MAGIC.to_vec();
        protocol::write_client(
            &mut out,
            &ClientMsg::Open {
                path: path.into(),
                auth: String::new(),
                attempt: String::new(),
            },
        )
        .unwrap();
        s.write_all(&out).unwrap();
        let mut magic = [0u8; 4];
        s.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, protocol::MAGIC);
        let (info, keyframes, features) = match protocol::read_server(&mut s).unwrap().0 {
            ServerMsg::Manifest {
                info,
                keyframes,
                features,
            } => (info, keyframes, features),
            m => panic!("expected a manifest, got {m:?}"),
        };
        Wire {
            s,
            info,
            keyframes,
            features,
        }
    }

    fn send(&mut self, m: ClientMsg) {
        let mut out = Vec::new();
        protocol::write_client(&mut out, &m).unwrap();
        self.s.write_all(&out).unwrap();
    }

    fn next(&mut self) -> (ServerMsg, usize) {
        protocol::read_server(&mut self.s).unwrap()
    }

    fn video(&self) -> TrackId {
        self.info.of_kind(Kind::Video).next().unwrap().id
    }

    /// Nothing more arrives within `d`.
    fn silent_for(&mut self, d: Duration) -> bool {
        self.s.set_read_timeout(Some(d)).unwrap();
        let mut b = [0u8; 1];
        let quiet = matches!(
            self.s.read(&mut b),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
        );
        self.s.set_read_timeout(None).unwrap();
        quiet
    }
}

#[test]
fn a_scrub_sends_one_keyframe_and_nothing_else() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut w = Wire::open(&srv, FILM);
    let video = w.video();
    let to = Us::from_ms(9_500);
    let kf = keyframe_before(to);
    assert!(w.keyframes.contains(&kf));
    w.send(ClientMsg::Scrub { gen: 1, to });
    match w.next().0 {
        ServerMsg::SeekOk {
            gen: 1, keyframe, ..
        } => assert_eq!(keyframe, kf),
        m => panic!("expected SEEK_OK, got {m:?}"),
    }
    let (p, wire) = match w.next() {
        (ServerMsg::Packet { gen: 1, packet }, n) => (packet, n),
        (m, _) => panic!("expected the keyframe, got {m:?}"),
    };
    assert_eq!(p.track, video);
    assert!(p.key);
    assert_eq!(p.pts, kf);
    assert!(
        w.silent_for(Duration::from_millis(300)),
        "more came after it"
    );
    let s = srv.stats();
    assert_eq!((s.scrubs, s.seeks, s.packets_out), (1, 0, 1), "{s:?}");
    assert_eq!(s.by_track.len(), 1, "only the picture: {:?}", s.by_track);
    eprintln!("one scrub: {wire} bytes on the wire");
    // The scrub picture's payload counts as media sent, its framing doesn't.
    let sess = srv.app().activity.active_sessions();
    assert_eq!(
        sess[0]
            .media_bytes
            .load(std::sync::atomic::Ordering::Relaxed),
        p.data.len() as u64
    );

    // A second step, then letting go: the stream picks up with sound from there.
    w.send(ClientMsg::Scrub {
        gen: 2,
        to: Us::from_ms(15_100),
    });
    assert!(matches!(w.next().0, ServerMsg::SeekOk { gen: 2, .. }));
    assert!(
        matches!(w.next().0, ServerMsg::Packet { gen: 2, ref packet } if packet.key && packet.track == video)
    );
    assert!(w.silent_for(Duration::from_millis(100)));
    w.send(ClientMsg::Seek {
        gen: 3,
        to: Us::from_ms(15_100),
    });
    assert!(matches!(w.next().0, ServerMsg::SeekOk { gen: 3, .. }));
    let mut kinds = std::collections::HashSet::new();
    for _ in 0..60 {
        if let ServerMsg::Packet { gen: 3, packet } = w.next().0 {
            kinds.insert(w.info.track(packet.track).unwrap().kind);
        }
    }
    assert!(
        kinds.contains(&Kind::Audio) && kinds.contains(&Kind::Video),
        "{kinds:?}"
    );
}

#[test]
fn a_scrub_past_the_last_keyframe_with_no_picture_selected_says_eof() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut w = Wire::open(&srv, FILM);
    // Only sound selected: there is no picture to preview.
    let audio = w.info.of_kind(Kind::Audio).next().unwrap().id;
    w.send(ClientMsg::Select {
        tracks: vec![audio],
    });
    w.send(ClientMsg::Scrub {
        gen: 1,
        to: Us::from_secs(5),
    });
    assert!(matches!(w.next().0, ServerMsg::SeekOk { gen: 1, .. }));
    assert!(matches!(w.next().0, ServerMsg::Eof { gen: 1 }));
    assert!(w.silent_for(Duration::from_millis(100)));
}

#[test]
fn a_scrub_never_waits_behind_the_window() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve_with(|c| {
        c.window = server::playing::pace::Window {
            min: protocol::WINDOW_FLOOR,
            max: protocol::WINDOW_FLOOR,
        }
    });
    let mut w = Wire::open(&srv, FILM);
    // Playing from the start, and never acknowledging: the server stops at its window.
    w.send(ClientMsg::Seek {
        gen: 1,
        to: Us::ZERO,
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(srv.stats().window_waits > 0);
    let to = Us::from_ms(17_000);
    let t = Instant::now();
    w.send(ClientMsg::Scrub { gen: 2, to });
    let mut stale = 0usize;
    let kf = loop {
        match w.next() {
            (
                ServerMsg::SeekOk {
                    gen: 2, keyframe, ..
                },
                _,
            ) => break keyframe,
            (ServerMsg::Packet { gen: 1, .. }, n) | (ServerMsg::SeekOk { gen: 1, .. }, n) => {
                stale += n
            }
            (m, _) => panic!("unexpected {m:?}"),
        }
    };
    let p = match w.next().0 {
        ServerMsg::Packet { gen: 2, packet } => packet,
        m => panic!("expected the keyframe, got {m:?}"),
    };
    let took = t.elapsed();
    assert!(p.key && p.pts == kf && kf == keyframe_before(to));
    assert!(
        stale as u64 <= protocol::WINDOW_FLOOR + (64 << 10),
        "{stale} stale bytes before the answer"
    );
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(w.silent_for(Duration::from_millis(200)));
}

fn local(path: &std::path::Path) -> Box<dyn Demuxer> {
    let src: Source = Arc::new(FileSource::open(path.to_str().unwrap()).unwrap());
    container::open(src).unwrap()
}

#[test]
fn the_demuxer_scrubs_as_a_local_file_does() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut net = ProtocolDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    let mut file = local(&lib.root.join(FILM));
    let video = net.info().of_kind(Kind::Video).next().unwrap().id;
    let all: Vec<TrackId> = net.info().tracks.iter().map(|t| t.id).collect();
    net.select(&all);
    file.select(&all);
    let same = |a: &Option<Packet>, b: &Option<Packet>| match (a, b) {
        (Some(a), Some(b)) => a.pts == b.pts && a.key && b.key && a.data == b.data,
        _ => false,
    };
    for ms in [0, 1_000, 9_500, 13_999, 15_100, 19_900, 4_000] {
        let to = Us::from_ms(ms);
        let (k1, p1) = net.scrub_frame(to, video).unwrap();
        let (k2, p2) = file.scrub_frame(to, video).unwrap();
        assert_eq!(k1, k2, "at {to}");
        assert_eq!(k1, keyframe_before(to), "at {to}");
        assert!(same(&p1, &p2), "at {to}");
        // After a scrub the stream waits for a seek.
        assert!(matches!(net.read(), Err(Error::Eof)));
    }
    // And a seek plays on as usual.
    net.seek(Us::from_secs(6)).unwrap();
    file.seek(Us::from_secs(6)).unwrap();
    for _ in 0..50 {
        let (a, b) = (net.read().unwrap(), file.read().unwrap());
        assert_eq!(
            (a.track, a.pts, a.data.len()),
            (b.track, b.pts, b.data.len())
        );
    }
    let s = srv.stats();
    assert_eq!(s.scrubs, 7, "{s:?}");
}

/// Only a little loaded ahead and kept behind, so seeks go to the server.
fn lean() -> Options {
    Options {
        buffer_ahead: Us::from_secs(2),
        history: Us::from_ms(500),
        start_after: Us::from_ms(300),
        resume_after: Us::from_ms(600),
        ..Options::default()
    }
}

fn audio_out(srv: &server::Handle, audio: TrackId) -> u64 {
    srv.stats().by_track.get(&audio).map_or(0, |t| t.0)
}

#[test]
fn a_burst_of_scrubs_settles_on_the_last_and_letting_go_plays_on_in_step() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(5.0, "some pictures", |r| r.shown_from(Us::ZERO) >= 24);
    let audio = r.opened().audio.unwrap();
    let flushes = r.world.lock().unwrap().audio_flushes;
    let mut before = 0;

    // A finger on the remote: 20 steps 10 ms apart, all over the film, ending at 13.5 s.
    let mut rng = Rng::new(11);
    let mut steps: Vec<Us> = (0..19)
        .map(|_| Us::from_ms(rng.below(19_000) as i64))
        .collect();
    let last = Us::from_ms(13_500);
    steps.push(last);
    let t = Instant::now();
    for (i, &to) in steps.iter().enumerate() {
        r.p().scrub(to);
        if i == 0 {
            r.wait(2.0, "the first preview", |r| {
                r.p().snapshot().stats.scrub_frames >= 1
            });
            // From here on, only previews.
            before = r.world.lock().unwrap().shown.len() - 1;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let audio_at_first = audio_out(&srv, audio);
    let kf = keyframe_before(last);
    r.wait(2.0, "the last preview", |r| {
        r.world.lock().unwrap().shown.last().map(|s| s.0) == Some(kf)
    });
    eprintln!("burst of 20 scrubs settled in {:?}", t.elapsed());
    std::thread::sleep(Duration::from_millis(250));
    {
        let w = r.world.lock().unwrap();
        // Only keyframes were shown while scrubbing, the last one last, and nothing since.
        let previews: Vec<Us> = w.shown[before..].iter().map(|s| s.0).collect();
        assert!(!previews.is_empty());
        assert!(
            previews.iter().all(|&p| p == keyframe_before(p)),
            "{previews:?}"
        );
        assert_eq!(previews.last(), Some(&kf));
        // The sound paused, and nothing flushed it step by step.
        assert!(
            w.audio_flushes - flushes <= 1,
            "{} flushes",
            w.audio_flushes - flushes
        );
    }
    let s = r.p().snapshot();
    assert!(s.scrubbing);
    assert_eq!(s.position, last);
    assert!(s.stats.scrub_frames >= 1 && s.stats.scrub_frames <= 20);
    assert_eq!(
        audio_out(&srv, audio),
        audio_at_first,
        "sound sent while scrubbing"
    );
    // Steps not sent yet when a newer one came were passed over.
    let sent = srv.stats().scrubs as u32;
    assert!(
        sent >= s.stats.scrub_frames && sent <= 20,
        "{sent} scrubs sent"
    );
    eprintln!(
        "{} previews, last {} ms, max {} ms, {:.1} KB each",
        s.stats.scrub_frames,
        s.stats.last_scrub_ms,
        s.stats.max_scrub_ms,
        s.stats.scrub_bytes as f64 / s.stats.scrub_frames as f64 / 1024.0
    );

    // Letting go: playing from the exact point, sound and picture together.
    let shown = r.world.lock().unwrap().shown.len();
    let t = Instant::now();
    r.p().commit_scrub(last, SeekMode::Exact);
    r.wait(2.0, "the first picture", |r| r.shown_from(last) >= 1);
    eprintln!("let go: first picture in {:?}", t.elapsed());
    r.wait(4.0, "playing on", |r| r.shown_from(last) >= 36);
    let w = r.world.lock().unwrap();
    let first = w.shown[shown..].first().unwrap().0;
    assert!(first >= last - Us::from_ms(42), "first picture {first}");
    assert!(w.audio_flushes - flushes <= 2);
    let sync = worst_sync(&w, last + Us::from_ms(300), last + Us::from_ms(1_400));
    drop(w);
    assert!(
        sync.is_some_and(|s| s < Us::from_ms(45)),
        "picture and sound {sync:?} apart"
    );
    let s = r.p().snapshot();
    assert!(!s.scrubbing && s.playing);
    assert_eq!(s.phase, Some(Phase::Ready));
    assert_eq!(s.stats.video_stalls, 0);
    assert!(audio_out(&srv, audio) > audio_at_first);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn scrubbing_while_paused_stays_paused_after_letting_go() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.p().pause();
    r.p().scrub(Us::from_secs(7));
    r.wait(2.0, "a preview", |r| {
        r.world.lock().unwrap().shown.last().map(|s| s.0) == Some(keyframe_before(Us::from_secs(7)))
    });
    r.p().commit_scrub(Us::from_secs(7), SeekMode::Keyframe);
    r.wait(2.0, "ready", |r| {
        let s = r.p().snapshot();
        s.phase == Some(Phase::Ready) && !s.scrubbing
    });
    let heard = r.last_heard();
    std::thread::sleep(Duration::from_millis(300));
    let s = r.p().snapshot();
    assert!(!s.playing);
    assert_eq!(s.position, keyframe_before(Us::from_secs(7)));
    assert_eq!(r.last_heard(), heard);
    r.p().play();
    r.wait(2.0, "playing", |r| r.shown_from(Us::from_secs(7)) >= 12);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn closing_while_scrubbing_is_quick() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    for ms in [3_000, 6_000, 9_000] {
        r.p().scrub(Us::from_ms(ms));
    }
    assert!(r.close() < Duration::from_millis(500));
}

/// A thumbnail drag's hints are advice: listed in the manifest, never answered, and the
/// stream carries on as if they never came (no generation, no seek, nothing sent).
#[test]
fn scrub_hints_are_heard_but_never_answered() {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut w = Wire::open(&srv, FILM);
    assert_ne!(w.features & protocol::FEATURE_SCRUB_HINT, 0);
    for s in [2, 4, 6, 8] {
        w.send(ClientMsg::ScrubHint {
            to: Us::from_secs(s),
        });
    }
    assert!(
        w.silent_for(server::playing::landing::AHEAD_SETTLE * 2),
        "a hint was answered"
    );
    let s = srv.stats();
    assert_eq!((s.scrubs, s.seeks, s.packets_out), (0, 0, 0), "{s:?}");
    // The next request is answered as the first.
    let to = Us::from_ms(9_500);
    w.send(ClientMsg::Seek { gen: 1, to });
    match w.next().0 {
        ServerMsg::SeekOk {
            gen: 1, keyframe, ..
        } => assert_eq!(keyframe, keyframe_before(to)),
        m => panic!("expected SEEK_OK, got {m:?}"),
    }
    match w.next().0 {
        ServerMsg::Packet { gen: 1, packet } => assert!(packet.pts >= keyframe_before(to)),
        m => panic!("expected a packet, got {m:?}"),
    }
    // Hints mid-stream leave it streaming on.
    w.send(ClientMsg::ScrubHint {
        to: Us::from_secs(1),
    });
    for _ in 0..20 {
        match w.next().0 {
            ServerMsg::Packet { gen: 1, .. } => {}
            ServerMsg::Eof { gen: 1 } => break,
            m => panic!("expected the stream to go on, got {m:?}"),
        }
    }
    assert_eq!(srv.stats().seeks, 1);
}
