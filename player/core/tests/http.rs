//! The network source against a small server on localhost that misbehaves on purpose:
//! connections dropped mid-body, or never answered at all.

use coreplayer::engine::{Event, Options, Phase, Player};
use coreplayer::io::{self, HttpOptions};
use coreplayer::sim::{SimConfig, SimPlatform};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
enum Mood {
    /// Serves every range in full.
    Good,
    /// Closes each connection after this many body bytes.
    Drops(usize),
    /// Accepts, reads the request, and never answers.
    Silent,
    /// Serves this many requests, then says 404 to every one after.
    GoneAfter(usize),
    /// The first connection brings this many bytes and closes; later ones never answer.
    ThenSilent(usize),
}

/// Serves `data` at http://127.0.0.1:<port>/clip with byte ranges.
fn serve(data: Arc<Vec<u8>>, mood: Mood) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/clip", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for (i, s) in l.incoming().flatten().enumerate() {
            let d = data.clone();
            let mood = match mood {
                Mood::GoneAfter(n) if i >= n => Mood::GoneAfter(0),
                Mood::GoneAfter(_) => Mood::Good,
                Mood::ThenSilent(n) if i == 0 => Mood::Drops(n),
                Mood::ThenSilent(_) => Mood::Silent,
                m => m,
            };
            std::thread::spawn(move || answer(s, &d, mood));
        }
    });
    url
}

fn answer(s: TcpStream, data: &[u8], mood: Mood) {
    let mut r = BufReader::new(&s);
    let mut range = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let l = line.trim_end().to_ascii_lowercase();
        if l.is_empty() {
            break;
        }
        if let Some(v) = l.strip_prefix("range: bytes=") {
            let (a, b) = v.split_once('-').unwrap();
            let a: usize = a.parse().unwrap();
            let b: usize = b.parse().unwrap_or(data.len() - 1).min(data.len() - 1);
            range = Some((a, b));
        }
    }
    if let Mood::Silent = mood {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    if let Mood::GoneAfter(_) = mood {
        let _ = (&s).write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let (a, b) = range.unwrap_or((0, data.len() - 1));
    if a >= data.len() {
        let _ = (&s).write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let head = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nAccept-Ranges: bytes\r\n\r\n",
        b - a + 1,
        data.len()
    );
    let mut w = &s;
    if w.write_all(head.as_bytes()).is_err() {
        return;
    }
    let body = &data[a..=b];
    let cut = match mood {
        Mood::Drops(n) => n.min(body.len()),
        _ => body.len(),
    };
    for c in body[..cut].chunks(16 << 10) {
        if w.write_all(c).is_err() {
            return;
        }
    }
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// Bytes whose value says where they are, so a wrong offset can't go unnoticed.
fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8).collect()
}

fn small_cache() -> HttpOptions {
    HttpOptions {
        cache: 1 << 20,
        read_ahead: 256 << 10,
        block: 64 << 10,
        read_timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    }
}

#[test]
fn reads_exactly_through_dropped_connections() {
    let data = Arc::new(pattern(3 << 20));
    let url = serve(data.clone(), Mood::Drops(200 << 10));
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
fn plays_over_a_flaky_network() {
    let clip = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv")).unwrap();
    let url = serve(Arc::new(clip), Mood::Drops(48 << 10));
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
fn closing_never_waits_on_a_silent_server() {
    let url = serve(Arc::new(pattern(1 << 20)), Mood::Silent);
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
fn a_clean_network_never_reconnects() {
    let data = Arc::new(pattern(2 << 20));
    let url = serve(data.clone(), Mood::Good);
    let src = io::open(&url, small_cache()).unwrap();
    let mut buf = vec![0u8; 64 << 10];
    for off in [0usize, 100_000, 1_500_000, 300_000, 2_000_000, 2_097_000] {
        let n = src.read_at(off as u64, &mut buf).unwrap();
        assert_eq!(&buf[..n], &data[off..off + n]);
    }
    assert_eq!(src.stats().reconnects, 0);
}

#[test]
fn follows_a_redirect() {
    let data = Arc::new(pattern(1 << 20));
    let real = serve(data.clone(), Mood::Good);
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
    let src = io::open(&moved, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    let n = src.read_at(500_000, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[500_000..500_000 + n]);
}

#[test]
fn a_file_gone_mid_play_fails_at_once() {
    let data = Arc::new(pattern(4 << 20));
    let url = serve(data.clone(), Mood::GoneAfter(1));
    let src = io::open(&url, small_cache()).unwrap();
    let mut buf = vec![0u8; 1000];
    let t = Instant::now();
    // Far past what the first response brought: every new request gets a 404.
    let r = src.read_at(3 << 20, &mut buf);
    assert!(matches!(r, Err(coreplayer::Error::Refused(_))), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn an_interrupt_frees_a_read_waiting_on_the_network() {
    let url = serve(Arc::new(pattern(4 << 20)), Mood::ThenSilent(100 << 10));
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
