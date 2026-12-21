//! The network source against a small server on localhost that misbehaves on purpose:
//! connections dropped mid-body, or never answered at all.

use crate::common;

use common::*;
use coreplayer::engine::{Event, Options, Phase, Player};
use coreplayer::io;
use coreplayer::sim::{SimConfig, SimPlatform};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
#[ignore = "slow soak"]
fn reads_exactly_through_dropped_connections() {
    let data = Arc::new(pattern(3 << 20));
    let url = serve(data.clone(), Mood::Drops(200 << 10)).url;
    let src = io::open(&url, small_cache()).unwrap();
    assert_eq!(src.len(), Some(data.len() as u64));
    // In order (the pump), then jumping about (direct fetches and redirects).
    let mut at = 0usize;
    let mut buf = vec![0u8; 50_000];
    while at < data.len() {
        let n = src.read_at(at as u64, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(&buf[..n], &data[at..at + n], "in order at {at}");
        at += n;
    }
    let mut seed = 7u64;
    for _ in 0..60 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let off = (seed >> 33) as usize % data.len();
        let n = src.read_at(off as u64, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(&buf[..n], &data[off..off + n], "jump to {off}");
    }
    assert_eq!(src.read_at(data.len() as u64, &mut buf).unwrap(), 0);
    assert!(src.stats().reconnects > 0);
}

#[test]
#[ignore = "slow soak"]
fn plays_over_a_flaky_network() {
    let clip = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv")).unwrap();
    let url = serve(Arc::new(clip), Mood::Drops(48 << 10)).url;
    let platform = Arc::new(SimPlatform::new(SimConfig::default()));
    let world = platform.world.clone();
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let e = errors.clone();
    let opts = Options {
        http: small_cache(),
        ..Default::default()
    };
    let p = Player::open(
        &url,
        platform,
        Arc::new(move |ev: Event| {
            if let Event::Error { message, .. } = ev {
                e.lock().unwrap().push(message);
            }
        }),
        opts,
    );
    let end = Instant::now() + Duration::from_secs(10);
    while world.lock().unwrap().shown.len() < 48 {
        assert!(Instant::now() < end, "stuck: {:?}", p.snapshot());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(p.snapshot().phase, Some(Phase::Ready));
    assert!(
        errors.lock().unwrap().is_empty(),
        "{:?}",
        errors.lock().unwrap()
    );
}

#[test]
#[ignore = "slow soak"]
fn closing_never_waits_on_a_silent_server() {
    let url = serve(Arc::new(pattern(1 << 20)), Mood::Silent).url;
    let platform = Arc::new(SimPlatform::new(SimConfig::default()));
    let p = Player::open(&url, platform, Arc::new(|_e: Event| {}), Options::default());
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    drop(p);
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "{:?}",
        t.elapsed()
    );
}

#[test]
#[ignore = "slow soak"]
fn a_clean_network_never_reconnects() {
    let data = Arc::new(pattern(2 << 20));
    let url = serve(data.clone(), Mood::Good).url;
    let src = io::open(&url, small_cache()).unwrap();
    let mut buf = vec![0u8; 64 << 10];
    for off in [0usize, 100_000, 1_500_000, 300_000, 2_000_000, 2_097_000] {
        let n = src.read_at(off as u64, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[off..off + n]);
    }
    assert_eq!(src.stats().reconnects, 0);
}

#[test]
#[ignore = "slow soak"]
fn follows_a_redirect_and_keeps_the_key_from_another_server() {
    let data = Arc::new(pattern(1 << 20));
    let server = serve(data.clone(), Mood::Good);
    let real = server.url.clone();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let moved = format!("http://{}/old", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(&s);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 2 {
                line.clear();
            }
            let reply =
                format!("HTTP/1.1 302 Found\r\nLocation: {real}\r\nContent-Length: 0\r\n\r\n");
            let _ = (&s).write_all(reply.as_bytes());
        }
    });
    let opts = io::HttpOptions {
        headers: vec![("Authorization".into(), "Bearer k".into())],
        ..small_cache()
    };
    let src = io::open(&moved, opts).unwrap();
    let mut buf = vec![0u8; 1000];
    let n = src.read_at(500_000, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[500_000..500_000 + n]);
    // The key was for the server asked, not the one it sent us to.
    let asked = server.asked.lock().unwrap().clone();
    assert!(
        !asked.is_empty() && asked.iter().all(|a| !a.key),
        "{asked:?}"
    );
}

/// A server that answers every range with the file from its start.
fn always_from_the_start(len: usize) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/clip", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let data = pattern(len);
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(&s);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 2 {
                line.clear();
            }
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes 0-{}/{len}\r\n\r\n",
                len - 1
            );
            let _ = (&s).write_all(head.as_bytes());
            let _ = (&s).write_all(&data);
        }
    });
    url
}

#[test]
#[ignore = "slow soak"]
fn bytes_from_the_wrong_place_are_never_taken() {
    let url = always_from_the_start(2 << 20);
    let src = io::open(&url, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    let t = Instant::now();
    let r = src.read_at(1 << 20, &mut buf);
    assert!(matches!(r, Err(coreplayer::Error::Unsupported(_))), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
#[ignore = "slow soak"]
fn a_server_that_cant_send_parts_is_not_played() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/clip", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(&s);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 2 {
                line.clear();
            }
            let _ = (&s).write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd");
        }
    });
    let r = io::open(&url, small_cache());
    assert!(
        matches!(r, Err(coreplayer::Error::Unsupported(_))),
        "{:?}",
        r.err()
    );
}

#[test]
#[ignore = "slow soak"]
fn a_file_gone_mid_play_fails_at_once() {
    let data = Arc::new(pattern(4 << 20));
    let url = serve(data.clone(), Mood::GoneAfter(1)).url;
    let src = io::open(&url, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    let t = Instant::now();
    // Far past what the first response brought: every new request gets a 404.
    let r = src.read_at(3 << 20, &mut buf);
    assert!(matches!(r, Err(coreplayer::Error::Refused(_))), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
#[ignore = "slow soak"]
fn a_slow_server_that_keeps_sending_is_waited_for() {
    let data = Arc::new(pattern(1 << 20));
    let url = serve(data.clone(), Mood::Trickles(40 << 10)).url;
    let opts = io::HttpOptions {
        read_timeout: Duration::from_secs(1),
        ..small_cache()
    };
    let src = io::open(&url, opts).unwrap();
    // The first block takes 1.6 s to come at this speed: longer than the read timeout, but
    // bytes arrive all along.
    let mut buf = vec![0u8; 1000];
    let n = src.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[..n]);
    // Far ahead, once the speed is known: fetched by itself, not waited for.
    let t = Instant::now();
    let n = src.read_at(900 << 10, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[900 << 10..(900 << 10) + n]);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

#[test]
#[ignore = "slow soak"]
fn an_interrupt_frees_a_read_waiting_on_the_network() {
    let url = serve(Arc::new(pattern(4 << 20)), Mood::ThenSilent(100 << 10)).url;
    let src = io::open(&url, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    // Just past what came: the pump is on its way there, over a connection that never answers.
    let s = src.clone();
    let waiting = std::thread::spawn(move || {
        let t = Instant::now();
        (s.read_at(130 << 10, &mut vec![0u8; 1000]), t.elapsed())
    });
    std::thread::sleep(Duration::from_millis(300));
    src.interrupt();
    let (r, took) = waiting.join().unwrap();
    assert!(matches!(r, Err(coreplayer::Error::Cancelled)), "{r:?}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    // The source carries on: what came is still there.
    assert!(src.read_at(0, &mut buf).unwrap() > 0);
}

#[test]
#[ignore = "slow soak"]
fn a_seek_back_into_loaded_bytes_sends_the_pump_on_past_them() {
    let data = Arc::new(pattern(4 << 20));
    let server = serve(data.clone(), Mood::Good);
    let src = io::open(&server.url, small_cache()).unwrap();
    let mut buf = vec![0u8; 64 << 10];
    let mut read = |src: &coreplayer::io::Source, at: u64| {
        let n = src.read_at(at, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[at as usize..at as usize + n]);
    };
    // Play a little: the pump runs a read-ahead (256 KB) past 128 KB.
    for at in (0..128 << 10).step_by(64 << 10) {
        read(&src, at);
    }
    std::thread::sleep(Duration::from_millis(200));
    // Jump far on, then back to the start: what is loaded there plays from memory, and the
    // pump should already be fetching what comes after it.
    src.will_read(3 << 20);
    read(&src, 3 << 20);
    std::thread::sleep(Duration::from_millis(200));
    let before = server.asked.lock().unwrap().len();
    src.will_read(0);
    for at in (0..256 << 10).step_by(64 << 10) {
        read(&src, at);
    }
    std::thread::sleep(Duration::from_millis(200));
    // Before the reader gets there: one request, from where the loaded bytes end.
    let asked = server.asked.lock().unwrap().clone();
    let after: Vec<u64> = asked[before..].iter().map(|a| a.from).collect();
    assert_eq!(after.len(), 1, "{asked:?}");
    assert!(
        after[0] >= 256 << 10,
        "pump went to {} (re-fetching)",
        after[0]
    );
    read(&src, 256 << 10);
}

#[test]
#[ignore = "slow soak"]
fn an_interrupt_or_cancel_frees_a_far_read_on_a_server_that_never_answers() {
    for cancel in [false, true] {
        let url = serve(Arc::new(pattern(4 << 20)), Mood::ThenSilent(100 << 10)).url;
        let src = io::open(&url, small_cache()).unwrap();
        // Far from the pump: fetched by itself, over a connection that never answers.
        let s = src.clone();
        let waiting = std::thread::spawn(move || {
            let t = Instant::now();
            (s.read_at(3 << 20, &mut vec![0u8; 1000]), t.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        if cancel {
            src.cancel();
        } else {
            src.interrupt();
        }
        let (r, took) = waiting.join().unwrap();
        assert!(matches!(r, Err(coreplayer::Error::Cancelled)), "{r:?}");
        assert!(took < Duration::from_secs(1), "cancel {cancel}: {took:?}");
    }
}

#[test]
#[ignore = "slow soak"]
fn halting_stops_a_source_still_opening() {
    let url = serve(Arc::new(pattern(1 << 20)), Mood::Silent).url;
    let halt = Arc::new(io::Halt::default());
    let opts = io::HttpOptions {
        halt: Some(halt.clone()),
        ..small_cache()
    };
    let opening = std::thread::spawn(move || {
        let t = Instant::now();
        (io::open(&url, opts).err(), t.elapsed())
    });
    std::thread::sleep(Duration::from_millis(300));
    halt.halt();
    let (r, took) = opening.join().unwrap();
    assert!(matches!(r, Some(coreplayer::Error::Cancelled)), "{r:?}");
    assert!(took < Duration::from_secs(1), "{took:?}");
}

#[test]
#[ignore = "slow soak"]
fn a_far_read_near_the_end_leaves_the_read_ahead_where_playing_is() {
    let data = Arc::new(pattern(4 << 20));
    let src = io::open(&serve(data.clone(), Mood::Good).url, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    src.read_at(0, &mut buf).unwrap();
    // An index at the end (Cues, mfra): fetched by itself, then read again from memory.
    let end = (4 << 20) - 1000;
    for _ in 0..2 {
        let n = src.read_at(end, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[end as usize..end as usize + n]);
    }
    std::thread::sleep(Duration::from_millis(400));
    // The pump stays a read-ahead (256 KB) past the start, not the whole file.
    let got = src.stats().bytes_in;
    assert!(got < 1 << 20, "pump ran off: {got} bytes in");
}

/// Small blocks under a large read-ahead, so its growth shows.
fn ramp_opts() -> io::HttpOptions {
    io::HttpOptions {
        cache: 8 << 20,
        read_ahead: 2 << 20,
        block: 16 << 10,
        read_timeout: Duration::from_secs(5),
        ..io::HttpOptions::default()
    }
}

#[test]
fn after_a_seek_the_read_ahead_starts_small_and_grows_with_reading() {
    let data = Arc::new(pattern(16 << 20));
    let src = io::open(&serve(data.clone(), Mood::Good).url, ramp_opts()).unwrap();
    let mut buf = vec![0u8; 16 << 10];
    src.read_at(0, &mut buf).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // A scrub: the picture at 8 MB, nothing read after it.
    let before = src.stats().bytes_in;
    src.will_read(8 << 20);
    let n = src.read_at(8 << 20, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[8 << 20..(8 << 20) + n]);
    std::thread::sleep(Duration::from_millis(300));
    let scrub = src.stats().bytes_in - before;
    assert!(
        scrub <= 6 * (16 << 10),
        "a lone picture pulled in {scrub} bytes"
    );
    // Playing on from there: the read-ahead grows towards its full 2 MB.
    let mut at = 8 << 20;
    while at < (9 << 20) {
        let n = src.read_at(at as u64, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[at..at + n]);
        at += n;
    }
    std::thread::sleep(Duration::from_millis(300));
    let played = src.stats().bytes_in - before;
    assert!(
        played >= (2 << 20) - (64 << 10),
        "read 1 MB on, but only {played} bytes came"
    );
    assert!(
        played <= (3 << 20) + (64 << 10),
        "ran past the read-ahead: {played}"
    );
}

#[test]
fn short_reads_share_one_connection() {
    let data = Arc::new(pattern(8 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let src = io::open(&server.url, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    src.read_at(0, &mut buf).unwrap();
    // Far, one-off reads (an index, a header): each a short request of its own.
    for off in [7usize << 20, 5 << 20, 6 << 20, 3 << 20] {
        let n = src.read_at(off as u64, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[off..off + n]);
    }
    let asked = server.asked.lock().unwrap().len();
    let conns = *server.connections.lock().unwrap();
    // The pump's own connection, and one more for every far read after the first.
    assert!(asked >= 5, "{asked} requests");
    assert_eq!(conns, 2, "{asked} requests over {conns} connections");
}

#[test]
fn an_expired_link_is_renewed_and_reading_goes_on() {
    let data = Arc::new(pattern(4 << 20));
    // The first link plays its opening response, then is refused for good.
    let old = serve(data.clone(), Mood::GoneAfter(1));
    let new = serve(data.clone(), Mood::Good);
    let renewals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (count, fresh) = (renewals.clone(), new.url.clone());
    let opts = io::HttpOptions {
        renew: Some(io::Renew(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(fresh.clone())
        }))),
        ..small_cache()
    };
    let src = io::open(&old.url, opts).unwrap();
    let mut buf = vec![0u8; 1000];
    // A far read refused by the old link goes to the new one; so does the pump, moved there.
    for off in [3usize << 20, 2 << 20] {
        src.will_read(off as u64);
        let n = src.read_at(off as u64, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[off..off + n]);
    }
    assert_eq!(renewals.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!new.asked.lock().unwrap().is_empty());
}

#[test]
fn a_renewed_link_to_another_file_is_not_taken() {
    let data = Arc::new(pattern(2 << 20));
    let old = serve(data.clone(), Mood::GoneAfter(1));
    let other = serve(Arc::new(pattern(3 << 20)), Mood::Good);
    let fresh = other.url.clone();
    let opts = io::HttpOptions {
        renew: Some(io::Renew(Arc::new(move || Ok(fresh.clone())))),
        ..small_cache()
    };
    let src = io::open(&old.url, opts).unwrap();
    let mut buf = vec![0u8; 1000];
    src.will_read(1 << 20);
    assert!(src.read_at(1 << 20, &mut buf).is_err());
}
