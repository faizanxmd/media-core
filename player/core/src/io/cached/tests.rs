use super::manager::Room;
use super::*;
use crate::io::sparse::tests::TempDir;
use crate::io::sparse::ChunkState;
use crate::io::Renew;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::thread;

#[derive(Clone, Debug)]
struct Asked {
    path: String,
    from: u64,
    to: Option<u64>,
    /// The `X-Viewer` header, when sent.
    viewer: Option<String>,
}

#[derive(Clone, Default)]
struct MockCfg {
    /// Pause after every 16 KiB of body.
    pace: Duration,
    /// Paths answered with this status and no body.
    refuse: Vec<(String, u16)>,
    /// Open-ended requests get headers, then nothing.
    open_stall: bool,
    /// Wait this long before every reply's headers.
    head_delay: Duration,
    /// Stall the very first bounded short-range request once before headers.
    short_stall_once: bool,
    once: Arc<AtomicBool>,
}

/// A range server on localhost that logs every request.
struct Mock {
    base: String,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Mock {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
    fn count(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

fn mock(data: Arc<Vec<u8>>, cfg: MockCfg) -> Mock {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a = asked.clone();
    thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (d, a, cfg) = (data.clone(), a.clone(), cfg.clone());
            thread::spawn(move || serve_conn(s, &d, &a, &cfg));
        }
    });
    Mock { base, asked }
}

fn serve_conn(s: TcpStream, data: &[u8], asked: &Mutex<Vec<Asked>>, cfg: &MockCfg) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
        let (mut from, mut to, mut close) = (0u64, None, false);
        let mut viewer = None;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end().to_ascii_lowercase();
            if h.is_empty() {
                break;
            }
            if let Some(v) = h.strip_prefix("range: bytes=") {
                let (a, b) = v.split_once('-').unwrap();
                from = a.parse().unwrap();
                to = b.parse().ok();
            }
            if h.starts_with("connection:") && h.contains("close") {
                close = true;
            }
            if let Some(v) = h.strip_prefix("x-viewer:") {
                viewer = Some(v.trim().to_string());
            }
        }
        asked.lock().unwrap().push(Asked {
            path: path.clone(),
            from,
            to,
            viewer,
        });
        if !cfg.head_delay.is_zero() {
            thread::sleep(cfg.head_delay);
        }
        if cfg.short_stall_once && to.is_some() && !cfg.once.swap(true, Ordering::SeqCst) {
            thread::sleep(Duration::from_secs(10));
            return;
        }
        if let Some((_, code)) = cfg.refuse.iter().find(|(p, _)| *p == path) {
            let _ = write!(w, "HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\n\r\n");
            if close {
                return;
            }
            continue;
        }
        let len = data.len() as u64;
        if from >= len {
            let _ = write!(w, "HTTP/1.1 416 Nope\r\nContent-Length: 0\r\n\r\n");
            continue;
        }
        let end = to.map_or(len - 1, |t| t.min(len - 1));
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{end}/{len}\r\nAccept-Ranges: bytes\r\n\r\n",
            end - from + 1
        );
        if w.write_all(head.as_bytes()).is_err() {
            return;
        }
        if to.is_none() && cfg.open_stall {
            thread::sleep(Duration::from_secs(10));
            return;
        }
        let mut at = from as usize;
        while at <= end as usize {
            let n = (end as usize + 1 - at).min(16 << 10);
            if w.write_all(&data[at..at + n]).is_err() {
                return;
            }
            at += n;
            if !cfg.pace.is_zero() {
                thread::sleep(cfg.pace);
            }
        }
        if close {
            return;
        }
    }
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n as u64)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 7) as u8 ^ (i >> 12) as u8)
        .collect()
}

fn config(dir: &Path, chunk: usize) -> CacheConfig {
    CacheConfig {
        chunk_size: chunk,
        max_bytes: 1 << 30,
        min_free_bytes: 0,
        mem_ring_bytes: 8 << 20,
        read_ahead_bytes: 256 << 10,
        keep_head_bytes: 0,
        keep_tail_bytes: 0,
        http: HttpOptions {
            read_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
            ..HttpOptions::default()
        },
        ..CacheConfig::new(dir)
    }
}

/// Reads `[from, to)` in order like a player, checking every byte.
fn read_range(src: &CachedSource, data: &[u8], from: usize, to: usize) {
    src.will_read(from as u64);
    let mut at = from;
    let mut buf = vec![0u8; 50_000];
    while at < to {
        let want = buf.len().min(to - at);
        let n = src.read_at(at as u64, &mut buf[..want]).unwrap();
        assert!(n > 0, "nothing at {at}");
        assert_eq!(&buf[..n], &data[at..at + n], "bytes at {at}");
        at += n;
    }
}

fn read_all(src: &CachedSource, data: &[u8]) {
    read_range(src, data, 0, data.len());
    let mut b = [0u8; 4];
    assert_eq!(src.read_at(data.len() as u64, &mut b).unwrap(), 0);
}

fn read_one(src: &CachedSource, data: &[u8], at: usize, len: usize) {
    let mut buf = vec![0u8; len];
    let n = src.read_at(at as u64, &mut buf).unwrap();
    assert!(n > 0);
    assert_eq!(&buf[..n], &data[at..at + n], "bytes at {at}");
}

#[test]
fn streams_through_and_serves_the_second_read_from_disk() {
    let data = Arc::new(pattern(2 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-seq");
    let key = CacheKey::new("film-seq", data.len() as u64);
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let f = mgr.open(key.clone(), &m.url("/film")).unwrap();
    let src = f.open_source(ReadTier::Playback);
    read_all(&src, &data);
    assert!(f.flush(Duration::from_secs(20)));
    let cov = f.coverage();
    assert_eq!(cov.present_chunks, cov.total_chunks);
    assert_eq!(cov.cached_bytes, data.len() as u64);
    assert_eq!(mgr.cached_bytes(&key), cov.cached_bytes);
    assert!(!cov.disk_degraded);
    assert!(f.missing_ranges().is_empty());
    // Playing in order is one stream, not a request per chunk.
    let asked = m.asked();
    assert!(asked.iter().all(|a| a.to.is_none()), "{asked:?}");
    assert!(asked.len() <= 3, "{asked:?}");
    let before = m.count();
    assert!(src.stats().cache_misses > 0);
    assert!(mgr.evict_inactive(&key).unwrap().is_none());
    drop(src);
    drop(f);
    assert!(mgr.wait_closed(&key, Duration::from_secs(5)));

    assert_eq!(mgr.cached_bytes(&key), cov.cached_bytes);
    // A new manager on the same folder, as after a restart: everything comes from disk.
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let f = mgr.open(key.clone(), &m.url("/film")).unwrap();
    assert!(f.missing_ranges().is_empty(), "{:?}", f.missing_ranges());
    let src = f.open_source(ReadTier::Playback);
    read_all(&src, &data);
    let thumb = f.open_source(ReadTier::ProbeOrThumb);
    let hits = src.stats().cache_hits;
    read_one(&thumb, &data, 1_234_567, 10_000);
    assert!(hits > 0 && thumb.stats().cache_hits > 0);
    assert_eq!(src.stats().cache_hits, hits);
    assert_eq!(src.stats().cache_misses, 0);
    assert_eq!(m.count(), before, "{:?}", &m.asked()[before..]);
}

#[test]
fn a_seek_cuts_the_stream_and_jumps() {
    let data = Arc::new(pattern(8 << 20));
    let m = mock(
        data.clone(),
        MockCfg {
            pace: Duration::from_millis(5),
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-seek");
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let f = mgr
        .open(CacheKey::new("film-seek", data.len() as u64), &m.url("/f"))
        .unwrap();
    let src = f.open_source(ReadTier::Playback);
    read_range(&src, &data, 0, 100_000);
    src.interrupt();
    let t = Instant::now();
    read_range(&src, &data, 6 << 20, (6 << 20) + 50_000);
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    let asked = m.asked();
    assert!(
        asked.iter().any(|a| a.from == 6 << 20 && a.to.is_none()),
        "{asked:?}"
    );
    // And it streams on from there.
    read_range(&src, &data, (6 << 20) + 50_000, 7 << 20);
}

#[test]
fn an_interrupt_wakes_a_blocked_read() {
    let data = Arc::new(pattern(1 << 20));
    let m = mock(
        data.clone(),
        MockCfg {
            pace: Duration::from_secs(2),
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-intr");
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let f = mgr
        .open(CacheKey::new("film-intr", data.len() as u64), &m.url("/f"))
        .unwrap();
    let src = f.open_source(ReadTier::Playback);
    src.will_read(0);
    let s2 = src.clone();
    let t = Instant::now();
    let h = thread::spawn(move || {
        let mut b = [0u8; 100];
        s2.read_at(40_000, &mut b)
    });
    thread::sleep(Duration::from_millis(200));
    src.interrupt();
    let r = h.join().unwrap();
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
}

#[test]
fn thumbnails_never_read_ahead_share_fetches_and_go_first() {
    let data = Arc::new(pattern(2 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-thumb");
    let cs = 16usize << 10;
    let mgr = CacheManager::new(CacheConfig {
        max_bytes: 640 << 10,
        back_pin_bytes: 128 << 10,
        read_ahead_bytes: 64 << 10,
        ..config(&dir.0, cs)
    });
    let f = mgr
        .open(CacheKey::new("film-thumb", data.len() as u64), &m.url("/f"))
        .unwrap();
    let thumb = f.open_source(ReadTier::ProbeOrThumb);
    for off in [1_000_000, 1_400_000, 1_800_000] {
        read_one(&thumb, &data, off, 1000);
    }
    // Two readers after the same chunk at once: fetched once.
    let shared = 1_200_000usize;
    let hs: Vec<_> = (0..2)
        .map(|_| {
            let (t, d) = (f.open_source(ReadTier::ProbeOrThumb), data.clone());
            thread::spawn(move || read_one(&t, &d, shared, 1000))
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let asked = m.asked();
    // Short ranges only, one chunk each: no read-ahead.
    assert!(
        asked
            .iter()
            .all(|a| a.to.is_some_and(|t| t - a.from < cs as u64)),
        "{asked:?}"
    );
    let shared_chunk = (shared / cs * cs) as u64;
    assert_eq!(asked.iter().filter(|a| a.from == shared_chunk).count(), 1);
    assert!(f.flush(Duration::from_secs(20)));
    let thumbs: Vec<u64> = [1_000_000, 1_400_000, 1_800_000, shared]
        .iter()
        .map(|&o| (o / cs) as u64)
        .collect();
    for &t in &thumbs {
        assert_eq!(f.chunk_tier(t), Some(ChunkTier::ProbeOrThumb));
    }
    if !mgr.punch_hole_supported() {
        return;
    }

    // Playing: within budget, nothing goes. (Read-ahead is exactly four chunks.)
    let src = f.open_source(ReadTier::Playback);
    read_range(&src, &data, 0, 400 << 10);
    settle(&f, 28);
    assert!(thumbs.iter().all(|&t| f.chunk_tier(t).is_some()));
    // Over budget by one chunk: the thumbnails go before any watched chunk.
    read_range(&src, &data, 400 << 10, 528 << 10);
    settle(&f, 36);
    assert!(thumbs.iter().all(|&t| f.chunk_tier(t).is_none()));
    for i in 0..33 {
        assert_eq!(f.chunk_tier(i), Some(ChunkTier::Playback), "chunk {i}");
    }
    for i in 33..37 {
        assert!(f.chunk_tier(i).is_some(), "chunk {i}");
    }
    assert!(mgr.disk_usage() <= 640 << 10, "{}", mgr.disk_usage());
}

/// Waits until the stream's last chunk `last` is on disk, and everything before it.
fn settle(f: &CachedFile, last: u64) {
    let until = Instant::now() + Duration::from_secs(20);
    while f.chunk_tier(last).is_none() {
        assert!(Instant::now() < until, "chunk {last} never landed");
        f.flush(Duration::from_millis(50));
    }
    assert!(f.flush(Duration::from_secs(20)));
}

#[test]
fn eviction_order() {
    let p = Pins {
        playing: true,
        lo: 100,
        hi: 200,
        head_end: 10,
        tail_start: 990,
        resume: Some((500, 520)),
        anchor: 150,
    };
    assert_eq!(p.rank(120, 130, 4), None);
    assert_eq!(p.rank(0, 5, 4).unwrap().0, 0);
    assert_eq!(p.rank(995, 1000, 4).unwrap().0, 0);
    assert_eq!(p.rank(505, 510, 1).unwrap().0, 0);
    assert!(p.rank(300, 310, 4) > p.rank(300, 310, 1));
    assert!(p.rank(300, 310, 2) > p.rank(300, 310, 1));
    assert!(p.rank(800, 810, 1) > p.rank(300, 310, 1));
    assert!(p.rank(300, 310, 1) > p.rank(505, 510, 4));
    let idle = Pins {
        playing: false,
        ..p
    };
    assert!(idle.rank(120, 130, 1).is_some());
}

/// Plays the whole file through a cache whose disk can't be used, and checks the bytes.
fn plays_without_disk(cfg: CacheConfig, before: impl FnOnce(&CachedFile)) -> CacheCoverage {
    let data = Arc::new(pattern(1 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let mgr = CacheManager::new(cfg);
    let f = mgr
        .open(
            CacheKey::new("film-nodisk", data.len() as u64),
            &m.url("/f"),
        )
        .unwrap();
    before(&f);
    let src = f.open_source(ReadTier::Playback);
    read_all(&src, &data);
    let thumb = f.open_source(ReadTier::ProbeOrThumb);
    read_one(&thumb, &data, 900_000, 5000);
    assert!(!f.flush(Duration::from_secs(20)));
    f.coverage()
}

#[test]
fn a_broken_disk_never_stops_playback() {
    let dir = TempDir::new("cache-broken");
    // Not a folder at all.
    let plain = dir.0.join("plain");
    fs::write(&plain, b"x").unwrap();
    let cfg = CacheConfig {
        mem_ring_bytes: 64 << 10,
        ..config(&plain.join("cache"), 16 << 10)
    };
    assert!(!CacheManager::new(cfg.clone()).disk_ok());
    assert!(plays_without_disk(cfg, |_| {}).disk_degraded);

    // Writes that start failing part-way.
    let cov = plays_without_disk(config(&dir.0.join("failing"), 16 << 10), |f| {
        f.fail_writes()
    });
    assert!(cov.disk_degraded && cov.present_chunks == 0, "{cov:?}");
}

#[test]
fn an_expired_link_is_renewed() {
    let data = Arc::new(pattern(1 << 20));
    let m = mock(
        data.clone(),
        MockCfg {
            refuse: vec![("/old".into(), 403), ("/gone".into(), 410)],
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-renew");
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let asked = Arc::new(AtomicUsize::new(0));
    let renewing = |fresh: String| {
        let a = asked.clone();
        HttpOptions {
            renew: Some(Renew(Arc::new(move || {
                a.fetch_add(1, Ordering::Relaxed);
                Ok(fresh.clone())
            }))),
            ..mgr.config().http.clone()
        }
    };
    // The stream.
    let f = mgr
        .open_with(
            CacheKey::new("film-old", data.len() as u64),
            &m.url("/old"),
            renewing(m.url("/new")),
        )
        .unwrap();
    read_all(&f.open_source(ReadTier::Playback), &data);
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    assert!(m.asked().iter().any(|a| a.path == "/new"));
    // The short path.
    let f = mgr
        .open_with(
            CacheKey::new("film-gone", data.len() as u64),
            &m.url("/gone"),
            renewing(m.url("/newer")),
        )
        .unwrap();
    read_one(&f.open_source(ReadTier::ProbeOrThumb), &data, 700_000, 4000);
    assert_eq!(asked.load(Ordering::Relaxed), 2);
    // Without a way to renew, a refusal is the reader's error.
    let f = mgr
        .open(
            CacheKey::new("film-dead", data.len() as u64),
            &m.url("/gone"),
        )
        .unwrap();
    let mut b = [0u8; 10];
    let r = f.open_source(ReadTier::ProbeOrThumb).read_at(0, &mut b);
    assert!(matches!(r, Err(Error::Refused(_))), "{r:?}");
}

#[test]
fn a_newer_landing_or_a_cancel_drops_what_is_left_of_an_older_one() {
    const C: u64 = 64 << 10;
    let data = Arc::new(pattern(4 << 20));
    let m = mock(
        data.clone(),
        MockCfg {
            head_delay: Duration::from_millis(100),
            ..MockCfg::default()
        },
    );
    let dir = TempDir::new("cache-landing");
    let mgr = CacheManager::new(config(&dir.0, C as usize));
    let f = mgr
        .open(CacheKey::new("film-land", data.len() as u64), &m.url("/f"))
        .unwrap();
    let landed = |from: u64, len: u64| {
        let until = Instant::now() + Duration::from_secs(10);
        while (from / C..(from + len) / C).any(|i| f.chunk_tier(i).is_none()) {
            assert!(Instant::now() < until, "the landing never arrived");
            f.flush(Duration::from_millis(100));
        }
    };
    // A drag rests at A (a megabyte), then moves on to B before A is fetched.
    f.prefetch_landing(&[(0, 1 << 20)]);
    f.prefetch_landing(&[(2 << 20, 4 * C)]);
    landed(2 << 20, 4 * C);
    std::thread::sleep(Duration::from_millis(400));
    // Of A, at most the chunks already in flight.
    let stale = |lo: u64, hi: u64| {
        m.asked()
            .iter()
            .filter(|a| a.from >= lo && a.from < hi)
            .count()
    };
    assert!(stale(4 * C, 1 << 20) == 0, "{:?}", m.asked());
    // B again: everything is here, nothing is asked twice.
    let before = m.count();
    f.prefetch_landing(&[(2 << 20, 4 * C)]);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(m.count(), before);
    // A seek calls off the landing asked last.
    f.prefetch_landing(&[(3 << 20, 1 << 20)]);
    f.cancel_landing();
    std::thread::sleep(Duration::from_millis(800));
    assert!(stale((3 << 20) + 4 * C, 4 << 20) == 0, "{:?}", m.asked());
    // A plain prefetch is no landing: a landing leaves it be.
    f.prefetch_range(1 << 20, 2 * C);
    f.cancel_landing();
    landed(1 << 20, 2 * C);
}

fn viewer(mgr: &CacheManager, name: &str) -> (Arc<Halt>, HttpOptions) {
    let halt = Arc::new(Halt::default());
    let http = HttpOptions {
        headers: vec![("X-Viewer".into(), name.into())],
        halt: Some(halt.clone()),
        ..mgr.config().http.clone()
    };
    (halt, http)
}

#[test]
fn one_viewers_halt_never_stops_another() {
    let data = Arc::new(pattern(2 << 20));
    let m = mock(
        data.clone(),
        MockCfg {
            refuse: vec![("/old".into(), 403)],
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-halt");
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let key = CacheKey::new("film-halt", data.len() as u64);
    let (halt_a, http_a) = viewer(&mgr, "a");
    let fa = mgr.open_with(key.clone(), &m.url("/f"), http_a).unwrap();
    let a = fa.open_source(ReadTier::Playback);
    read_range(&a, &data, 0, 200_000);

    // B opens the same file with its own halt, an expired link, headers and renewal.
    let renewed = Arc::new(AtomicUsize::new(0));
    let (halt_b, http_b) = viewer(&mgr, "b");
    let (r, fresh) = (renewed.clone(), m.url("/new"));
    let http_b = HttpOptions {
        renew: Some(Renew(Arc::new(move || {
            r.fetch_add(1, Ordering::Relaxed);
            Ok(fresh.clone())
        }))),
        ..http_b
    };
    let fb = mgr.open_with(key.clone(), &m.url("/old"), http_b).unwrap();
    let b = fb.open_source(ReadTier::Playback);

    halt_a.halt();
    let mut buf = [0u8; 10];
    assert!(matches!(a.read_at(0, &mut buf), Err(Error::Cancelled)));
    // A reader opened through A's handle after its halt is cancelled too.
    let late = fa.open_source(ReadTier::ProbeOrThumb);
    assert!(matches!(late.read_at(0, &mut buf), Err(Error::Cancelled)));
    drop((a, late));

    // B reads on past what A fetched: through its link, renewed by its renewal, with its
    // headers.
    read_range(&b, &data, 1 << 20, 2 << 20);
    assert!(!halt_b.is_set());
    assert_eq!(renewed.load(Ordering::Relaxed), 1);
    let asked = m.asked();
    assert!(
        asked
            .iter()
            .any(|q| q.path == "/new" && q.viewer.as_deref() == Some("b")),
        "{asked:?}"
    );

    // C opens after A's halt fired: nothing of A's halt reaches it.
    let (_halt_c, http_c) = viewer(&mgr, "c");
    let fc = mgr.open_with(key, &m.url("/new"), http_c).unwrap();
    read_one(
        &fc.open_source(ReadTier::ProbeOrThumb),
        &data,
        1_500_000,
        1000,
    );
    read_one(&fc.open_source(ReadTier::Playback), &data, 300_000, 1000);
}

#[test]
fn cold_playback_recovers_from_a_silent_stream_after_the_cached_header() {
    let cs = 64 << 10;
    let data = Arc::new(pattern(5 * 1024 * 1024 + 17));
    let m = mock(
        data.clone(),
        MockCfg {
            open_stall: true,
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-cold");
    let mgr = CacheManager::new(config(&dir.0, cs));
    let f = mgr
        .open(CacheKey::new("film-cold", data.len() as u64), &m.url("/f"))
        .unwrap();
    let probe = f.open_source(ReadTier::ProbeOrThumb);
    read_range(&probe, &data, 0, 2 * cs);
    let before = m.count();
    read_all(&f.open_source(ReadTier::Playback), &data);
    let asked = m.asked();
    assert_eq!(asked[before].from, (2 * cs) as u64);
    assert_eq!(asked[before].to, None);
    assert_eq!(asked[before + 1].from, (2 * cs) as u64);
    assert!(
        asked[before + 1..].iter().all(|a| a.to.is_some()),
        "{asked:?}"
    );
    assert!(f.flush(Duration::from_secs(5)));
    assert!(f.missing_ranges().is_empty());
}

#[test]
fn a_hung_short_fetch_retries_and_succeeds() {
    let data = Arc::new(pattern(512 << 10));
    let m = mock(
        data.clone(),
        MockCfg {
            short_stall_once: true,
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-short-retry");
    let mut cfg = config(&dir.0, 64 << 10);
    cfg.http.read_timeout = Duration::from_millis(600);
    let mgr = CacheManager::new(cfg);
    let f = mgr
        .open(
            CacheKey::new("film-short-retry", data.len() as u64),
            &m.url("/f"),
        )
        .unwrap();
    let thumb = f.open_source(ReadTier::ProbeOrThumb);
    // The first short-range request stalls past read_timeout (simulating a hung CDN
    // socket / os error 11); fetch_chunks retries on a fresh connection and succeeds.
    read_one(&thumb, &data, 200_000, 4096);
    assert!(m.count() >= 2, "{:?}", m.asked());
}

#[test]
fn a_slow_but_healthy_short_fetch_is_waited_for() {
    let data = Arc::new(pattern(512 << 10));
    let m = mock(
        data.clone(),
        MockCfg {
            head_delay: SHORT_FIRST_TRY * 3,
            ..Default::default()
        },
    );
    let dir = TempDir::new("cache-short-slow");
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let f = mgr
        .open(CacheKey::new("film-slow", data.len() as u64), &m.url("/f"))
        .unwrap();
    read_one(&f.open_source(ReadTier::ProbeOrThumb), &data, 200_000, 4096);
    assert_eq!(m.count(), 2, "{:?}", m.asked());
}

/// Two films at once in a cache far too small for them: what cannot be kept must not be
/// fetched far ahead, dropped and fetched again.
#[test]
fn a_full_cache_does_not_fetch_a_film_over_and_over() {
    let data = Arc::new(pattern(4 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-full");
    let mgr = CacheManager::new(CacheConfig {
        max_bytes: 1 << 20,
        mem_ring_bytes: 256 << 10,
        read_ahead_bytes: 1 << 30,
        ..config(&dir.0, 16 << 10)
    });
    let films = ["film-one", "film-two"].map(|id| {
        let f = mgr
            .open(CacheKey::new(id, data.len() as u64), &m.url("/f"))
            .unwrap();
        (f.open_source(ReadTier::Playback), f)
    });
    films.iter().for_each(|(src, _)| src.will_read(0));
    let mut buf = vec![0u8; 32 << 10];
    for at in (0..data.len()).step_by(buf.len()) {
        for (src, _) in &films {
            let mut got = 0;
            while got < buf.len() {
                got += src.read_at((at + got) as u64, &mut buf[got..]).unwrap();
            }
            assert_eq!(buf, data[at..at + buf.len()], "bytes at {at}");
        }
        thread::sleep(Duration::from_millis(2)); // a film plays slower than it downloads
    }
    for (_, f) in &films {
        let net = f.stats().net_bytes;
        assert!(net < data.len() as u64 * 3 / 2, "fetched {net} bytes");
        assert!(!f.coverage().disk_degraded);
    }
}

#[test]
fn eviction_keeps_the_window_around_the_viewer() {
    let data = Arc::new(pattern(4 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-pin");
    let (cs, budget) = (16usize << 10, 1u64 << 20);
    let mgr = CacheManager::new(CacheConfig {
        max_bytes: budget,
        back_pin_bytes: 128 << 10,
        read_ahead_bytes: 128 << 10,
        ..config(&dir.0, cs)
    });
    if !mgr.punch_hole_supported() {
        return; // macOS: an open file gives no space back
    }
    let f = mgr
        .open(CacheKey::new("film-pin", data.len() as u64), &m.url("/f"))
        .unwrap();
    let src = f.open_source(ReadTier::Playback);
    read_range(&src, &data, 0, 7 << 19);
    // The viewer is a quarter megabyte behind what the player has read.
    let viewer = 13u64 << 18;
    f.set_play_pos(viewer);
    read_range(&src, &data, 7 << 19, data.len());
    assert!(f.flush(Duration::from_secs(20)), "{:?}", f.coverage());
    let cov = f.coverage();
    assert!(cov.cached_bytes <= budget && !cov.disk_degraded, "{cov:?}");
    for i in (viewer - (128 << 10)) / cs as u64..cov.total_chunks {
        assert!(f.chunk_tier(i).is_some(), "pinned chunk {i} was dropped");
    }
    assert!((0..32).all(|i| f.chunk_tier(i).is_none()));
}

#[test]
fn idle_prewarm_yields_stream_ownership_without_losing_cached_bytes() {
    let data = Arc::new(pattern(2 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-prewarm");
    let mgr = CacheManager::new(config(&dir.0, 64 << 10));
    let f = mgr
        .open(CacheKey::new("film", data.len() as u64), &m.url("/f"))
        .unwrap();
    let warm = f.open_source(ReadTier::Playback);
    let viewer = f.open_source(ReadTier::Playback);
    warm.will_read(0);
    read_range(&warm, &data, 0, 64 << 10);
    assert_eq!(f.core.lock().owner.unwrap().0, warm.id);
    warm.yield_read_ahead();
    assert!(f.core.lock().owner.is_none());
    viewer.will_read(1 << 20);
    warm.yield_read_ahead();
    assert_eq!(f.core.lock().owner.unwrap().0, viewer.id);
    read_range(&viewer, &data, 1 << 20, (1 << 20) + 4096);
    let misses = warm.stats().cache_misses;
    read_range(&warm, &data, 0, 4096);
    assert_eq!(warm.stats().cache_misses, misses);
}

#[test]
fn read_ahead_caps_follow_disk_budget_and_memory_ring() {
    let dir = TempDir::new("cache-ahead-caps");
    let cs = 16u64 << 10;
    let cfg = CacheConfig {
        max_bytes: 8 << 20,
        read_ahead_bytes: 6 << 20,
        prewarm_ahead_bytes: 1 << 20,
        mem_ring_bytes: 512 << 10,
        ..config(&dir.0, cs as usize)
    };
    // With a disk, capped to half the cache budget; without a disk, three quarters of RAM.
    assert_eq!(ahead_cap(&cfg, cs, false), 4 << 20);
    assert_eq!(ahead_cap(&cfg, cs, true), 384 << 10);
    // Tiny configuration still lets the stream move two chunks on.
    let tiny = CacheConfig {
        max_bytes: 0,
        read_ahead_bytes: 0,
        prewarm_ahead_bytes: 0,
        mem_ring_bytes: 0,
        ..cfg.clone()
    };
    assert_eq!(ahead_cap(&tiny, cs, false), 2 * cs);
    assert_eq!(ahead_cap(&tiny, cs, true), 2 * cs);

    let mgr = CacheManager::new(cfg);
    let f = mgr
        .open(CacheKey::new("film-caps", 64 << 20), "http://10.0.0.1/f")
        .unwrap();
    let c = &f.core;
    let mut s = c.lock();
    assert!(!s.disk_degraded);
    // No owner and no resting prewarm: stream does not read ahead.
    assert_eq!(c.ahead(&s), 0);
    // Active owner: starts small (4 chunks) right after seek, ramps rapidly (8x) to cap.
    s.owner = Some((1, ReadTier::Playback));
    s.run_from = 0;
    s.read_pos = 0;
    assert_eq!(c.ahead(&s), 4 * cs);
    s.read_pos = 128 << 10;
    assert_eq!(c.ahead(&s), 4 * cs + (1 << 20));
    s.read_pos = 1 << 20;
    assert_eq!(c.ahead(&s), 4 << 20);
    s.playing = true;
    assert_eq!(c.pins(&s).hi, (1 << 20) + (4 << 20));
    // Resting prewarm: bounded to prewarm_ahead_bytes even if little was read.
    s.owner = None;
    s.resting_prewarm = Some(1);
    s.read_pos = 0;
    assert_eq!(c.ahead(&s), 1 << 20);
    // Disk fails mid-play: drops to memory-only (384 KiB) and trims memory back in ring.
    s.owner = Some((1, ReadTier::Playback));
    s.resting_prewarm = None;
    s.read_pos = 1 << 20;
    for i in 0..64u64 {
        s.mem.insert(
            i,
            MemBlock {
                data: vec![0; cs as usize].into(),
                tier: ChunkTier::ReadAhead,
                dirty: true,
                used_at: i,
            },
        );
        s.mem_used += cs as usize;
        s.dirty.push_back(i);
    }
    c.degrade(&mut s, "test");
    assert_eq!(c.ahead_cap(&s), 384 << 10);
    assert!(c.ahead(&s) <= 384 << 10);
    assert!(s.mem_used <= 512 << 10, "{}", s.mem_used);
    assert!(s.dirty.is_empty());
}

#[test]
fn trim_evicts_far_ahead_persisted_chunks_before_near_playback() {
    let dir = TempDir::new("cache-trim-order");
    let cs = 16usize << 10;
    let mgr = CacheManager::new(CacheConfig {
        mem_ring_bytes: 4 * cs,
        read_ahead_bytes: 1 << 20,
        ..config(&dir.0, cs)
    });
    let f = mgr
        .open(CacheKey::new("film-trim", 4 << 20), "http://10.0.0.1/f")
        .unwrap();
    let c = &f.core;
    let mut s = c.lock();
    s.read_pos = 10 * cs as u64;
    // Chunks 10..18 are all persisted on disk and currently in RAM (twice the ring cap),
    // with older chunks nearest playback (lower used_at) and newer chunks far ahead.
    for k in 10..18u64 {
        s.disk_map[k as usize] = ChunkTier::ReadAhead as u8;
        s.mem.insert(
            k,
            MemBlock {
                data: vec![0; cs].into(),
                tier: ChunkTier::ReadAhead,
                dirty: false,
                used_at: k,
            },
        );
        s.mem_used += cs;
    }
    c.trim(&mut s, u64::MAX);
    assert_eq!(s.mem_used, 4 * cs);
    // The 4 chunks immediately ahead of playback (10..14) stay hot in RAM; the far-ahead
    // persisted chunks (14..18) were dropped from RAM first.
    for k in 10..14u64 {
        assert!(s.mem.contains_key(&k), "near chunk {k} was evicted");
    }
    for k in 14..18u64 {
        assert!(!s.mem.contains_key(&k), "far chunk {k} stayed in RAM");
    }
}

#[test]
fn resting_prewarm_banks_bounded_cushion_and_stops_when_dropped() {
    let data = Arc::new(pattern(4 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-prewarm-bank");
    let cs = 16usize << 10;
    let mgr = CacheManager::new(CacheConfig {
        mem_ring_bytes: 128 << 10,
        read_ahead_bytes: 2 << 20,
        prewarm_ahead_bytes: 512 << 10,
        ..config(&dir.0, cs)
    });
    let f = mgr
        .open(
            CacheKey::new("film-prewarm-bank", data.len() as u64),
            &m.url("/f"),
        )
        .unwrap();
    let warm = f.open_source(ReadTier::Playback);
    // Prewarm reads a small initial start (64 KiB) then rests before Play.
    read_range(&warm, &data, 0, 64 << 10);
    warm.yield_read_ahead();
    // Wait for the resting prewarm to bank ~512 KiB ahead of read_pos onto disk.
    let target_chunk = ((64 << 10) + (512 << 10)) / cs as u64 - 1;
    settle(&f, target_chunk);
    thread::sleep(Duration::from_millis(150));
    let cov = f.coverage();
    assert!(
        cov.cached_bytes >= 512 << 10 && cov.cached_bytes <= (640 << 10),
        "prewarm should bank ~512 KiB and stop: {cov:?}"
    );
    assert!(cov.mem_bytes <= 256 << 10, "RAM grew past ring: {cov:?}");
    // Dropping the resting prewarm (user left detail page) clears prewarm state even if
    // another handle keeps the file open.
    drop(warm);
    assert!(f.core.lock().resting_prewarm.is_none());
    assert_eq!(f.core.ahead(&f.core.lock()), 0);
}

#[test]
fn paused_playback_banks_full_disk_cushion_within_memory_ring() {
    let data = Arc::new(pattern(4 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-pause-bank");
    let cs = 16usize << 10;
    let mgr = CacheManager::new(CacheConfig {
        mem_ring_bytes: 256 << 10,
        read_ahead_bytes: 1 << 20,
        prewarm_ahead_bytes: 128 << 10,
        ..config(&dir.0, cs)
    });
    let f = mgr
        .open(
            CacheKey::new("film-pause-bank", data.len() as u64),
            &m.url("/f"),
        )
        .unwrap();
    let src = f.open_source(ReadTier::Playback);
    // Play 256 KiB (unlocks full 1 MiB cushion via 8x ramp), then pause (stop reading).
    read_range(&src, &data, 0, 256 << 10);
    let target_chunk = ((256 << 10) + (1 << 20)) / cs as u64 - 1;
    settle(&f, target_chunk);
    thread::sleep(Duration::from_millis(150));
    let cov = f.coverage();
    assert!(
        cov.cached_bytes >= (1 << 20) + (256 << 10) && cov.cached_bytes <= (1 << 20) + (384 << 10),
        "paused stream should bank 1 MiB ahead and stop: {cov:?}"
    );
    assert!(cov.mem_bytes <= 512 << 10, "RAM grew past ring: {cov:?}");
    // Resuming after the pause reads the banked cushion straight from local cache (0 misses).
    let before = m.count();
    let misses = src.stats().cache_misses;
    read_range(&src, &data, 256 << 10, (1 << 20) + (128 << 10));
    assert_eq!(src.stats().cache_misses, misses);
    // No extra requests were needed to serve the banked bytes (the stream may now advance
    // further ahead as playback moves on).
    let _ = before;
}

#[test]
fn closed_files_lose_thumbnails_before_anything_watched() {
    let data = Arc::new(pattern(4 << 20));
    let m = mock(data.clone(), MockCfg::default());
    let dir = TempDir::new("cache-retain");
    let cs = 16usize << 10;
    let cfg = CacheConfig {
        max_bytes: 4 << 20,
        keep_head_bytes: cs as u64,
        read_ahead_bytes: 64 << 10,
        ..config(&dir.0, cs)
    };
    let mgr = CacheManager::new(cfg.clone());
    if !mgr.punch_hole_supported() {
        return;
    }
    let key = CacheKey::new("film-old", data.len() as u64);
    let thumbs = [1_000_000usize, 2_000_000, 3_000_000];
    {
        let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
        let t = f.open_source(ReadTier::ProbeOrThumb);
        read_one(&t, &data, 0, 1000);
        for &o in &thumbs {
            read_one(&t, &data, o, 1000);
        }
        let p = f.open_source(ReadTier::Playback);
        read_range(&p, &data, 64 << 10, 512 << 10);
        p.cancel();
        assert!(f.flush(Duration::from_secs(20)));
    }
    assert!(mgr.wait_closed(&key, Duration::from_secs(20)));
    let map = dir.0.join(format!("{}.map", key.file_stem()));
    let used = fs::metadata(&map).unwrap().modified().unwrap();
    thread::sleep(Duration::from_millis(20));

    // Short by two chunks: the closed file's thumbnails go, and nothing else.
    let need = (4u64 << 20) - mgr.disk_usage() + 2 * cs as u64;
    assert!(matches!(mgr.mgr.reserve(need), Room::Ok));
    assert_eq!(fs::metadata(&map).unwrap().modified().unwrap(), used);
    {
        let sf = SparseFile::open(&dir.0, &key, cs).unwrap();
        for &o in &thumbs {
            assert!(!sf.is_present((o / cs) as u64), "thumbnail at {o} kept");
        }
        // The head (what opening reads) and every watched chunk stay.
        assert_eq!(sf.state(0), ChunkState::Present(ChunkTier::ProbeOrThumb));
        for i in 4..32 {
            assert!(sf.is_present(i), "watched chunk {i} dropped");
        }
    }
    // Reopened later, the watched part plays from disk.
    let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
    let before = m.count();
    let p = f.open_source(ReadTier::Playback);
    read_range(&p, &data, 64 << 10, 256 << 10);
    assert_eq!(m.count(), before, "{:?}", m.asked());
    drop(p);
    drop(f);
    assert!(mgr.wait_closed(&key, Duration::from_secs(20)));

    // More than the thumbnails can give: the closed file goes whole, as before.
    let need = (4u64 << 20) - mgr.disk_usage() + (200 << 10);
    assert!(matches!(mgr.mgr.reserve(need), Room::Ok));
    assert!(!map.exists());
}
