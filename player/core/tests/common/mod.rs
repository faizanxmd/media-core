//! What the test files share: a player on simulated hardware with its events recorded, a
//! byte-range server on localhost that misbehaves on purpose, and seeded randomness.
// Each test file uses only some of this.
#![allow(dead_code)]

use coreplayer::engine::{Event, Options, Phase, Player, Prewarm};
use coreplayer::io::HttpOptions;
use coreplayer::sim::{SimConfig, SimPlatform, World};
use coreplayer::Us;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MKV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv");
pub const MP4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mp4");
pub const GAP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/gap.mkv");
/// 18 s of picture with one keyframe every 12.5 s, and 20 s of sound.
pub const LONG_GOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/longgop.mkv");
/// 20 s of picture with only 8 s of sound (AC-3).
pub const SHORT_SOUND: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/shortsound.mkv");
/// 20 s of picture and no sound.
pub const PICTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/picture.mkv");
/// 20 s with two sound tracks: AC-3 in English, AAC in French.
pub const DUAL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dual.mkv");

/// xorshift: the same run every time for the same seed.
pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        // Never zero, and nearby seeds start far apart.
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    /// True `percent` times in a hundred.
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// Seeds for a seeded test: `n` of them, and `n` more for every extra round asked for with
/// CORE_TORTURE_ROUNDS (a long soak: `CORE_TORTURE_ROUNDS=20 cargo test --test torture`).
pub fn seeds(base: u64, n: u64) -> Vec<u64> {
    let rounds: u64 = std::env::var("CORE_TORTURE_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(1)
        .max(1);
    (0..rounds)
        .flat_map(|r| (0..n).map(move |i| base + r * 1_000 + i))
        .collect()
}

pub struct Run {
    pub player: Option<Player>,
    pub events: Arc<Mutex<Vec<Event>>>,
    pub world: Arc<Mutex<World>>,
}

pub fn start(uri: &str, opts: Options) -> Run {
    start_on(uri, opts, SimConfig::default())
}

pub fn start_on(uri: &str, opts: Options, cfg: SimConfig) -> Run {
    let platform = Arc::new(SimPlatform::new(cfg));
    let world = platform.world.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    let player = Player::open(
        uri,
        platform,
        Arc::new(move |ev: Event| e.lock().unwrap().push(ev)),
        opts,
    );
    Run {
        player: Some(player),
        events,
        world,
    }
}

/// A simulated device to prewarm on, then play on with `start_prepared`.
pub fn sim() -> Arc<SimPlatform> {
    Arc::new(SimPlatform::new(SimConfig::default()))
}

/// Presses Play on a prewarmed session, on the device it was prewarmed for.
pub fn start_prepared(pw: Prewarm, platform: Arc<SimPlatform>, opts: Options) -> Run {
    let world = platform.world.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    let player = Player::open_prepared(
        pw,
        platform,
        Arc::new(move |ev: Event| e.lock().unwrap().push(ev)),
        opts,
    );
    Run {
        player: Some(player),
        events,
        world,
    }
}

impl Run {
    pub fn p(&self) -> &Player {
        self.player.as_ref().unwrap()
    }

    /// Waits until `f` holds, failing the test with `what` after `secs`.
    pub fn wait(&self, secs: f64, what: &str, f: impl Fn(&Run) -> bool) {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while !f(self) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; snapshot {:?}; phases {:?}; errors {:?}",
                self.p().snapshot(),
                self.phases(),
                self.errors()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn phase(&self) -> Option<Phase> {
        self.p().snapshot().phase
    }

    pub fn phases(&self) -> Vec<Phase> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Phase(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    pub fn errors(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Error { kind, message } => Some(format!("{kind}: {message}")),
                _ => None,
            })
            .collect();
        out.extend(self.world.lock().unwrap().errors.iter().cloned());
        out
    }

    /// Pictures shown with pts in `from..to`.
    pub fn shown_between(&self, from: Us, to: Us) -> usize {
        let w = self.world.lock().unwrap();
        w.shown
            .iter()
            .filter(|(p, _)| (from..to).contains(p))
            .count()
    }

    /// The latest picture shown, by pts.
    pub fn last_shown(&self) -> Option<Us> {
        self.world.lock().unwrap().shown.iter().map(|s| s.0).max()
    }

    /// The media time last heard from the speakers.
    pub fn last_heard(&self) -> Us {
        self.world
            .lock()
            .unwrap()
            .heard
            .last()
            .map_or(Us::ZERO, |h| h.1)
    }

    /// The tracks the player opened with.
    pub fn opened(&self) -> coreplayer::engine::Opened {
        self.events
            .lock()
            .unwrap()
            .iter()
            .find_map(|e| match e {
                Event::Opened(o) => Some(o.clone()),
                _ => None,
            })
            .expect("opened")
    }

    /// Whether the first picture is up.
    pub fn first_frame(&self) -> bool {
        self.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::FirstFrame))
    }

    pub fn shown_from(&self, t: Us) -> usize {
        self.world
            .lock()
            .unwrap()
            .shown
            .iter()
            .filter(|(pts, _)| *pts >= t)
            .count()
    }

    /// Closes the player and returns how long that took.
    pub fn close(&mut self) -> Duration {
        let t = Instant::now();
        drop(self.player.take());
        t.elapsed()
    }
}

/// How far apart picture and sound were for frames shown with pts in `from..to`: the worst
/// difference between a frame's pts and the media time heard when it was on screen.
pub fn worst_sync(w: &World, from: Us, to: Us) -> Option<Us> {
    let heard = &w.heard;
    let at = |ns: i64| -> Option<Us> {
        let i = heard.partition_point(|h| h.0 <= ns);
        let (a, b) = (*heard.get(i.checked_sub(1)?)?, *heard.get(i)?);
        (b.0 - a.0 < 50_000_000).then(|| a.1 + Us((ns - a.0) / 1000))
    };
    w.shown
        .iter()
        .filter(|(pts, _)| (from..to).contains(pts))
        .filter_map(|(pts, ns)| at(*ns).map(|h| Us((*pts - h).0.abs())))
        .max()
}

// ---- The server ----

/// What the server serves: bytes at any offset of a file that may be far bigger than memory.
pub trait Body: Send + Sync {
    fn len(&self) -> u64;
    fn fill(&self, offset: u64, buf: &mut [u8]);
}

impl Body for Vec<u8> {
    fn len(&self) -> u64 {
        self.len() as u64
    }
    fn fill(&self, offset: u64, buf: &mut [u8]) {
        let o = offset as usize;
        buf.copy_from_slice(&self[o..o + buf.len()]);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Mood {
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
    /// Every connection picks one of the bad ways below, from the seed and its number.
    Chaos(u64),
    // What chaos picks from (and Good, and Drops):
    /// Stops for this many ms after this many body bytes, then carries on.
    Stalls(usize, u64),
    /// Sends the body at about this many bytes a second.
    Trickles(usize),
    /// 503 Service Unavailable.
    Busy,
    /// Closes without a word.
    Hangs,
    /// Waits this many ms before the status line.
    Late(u64),
    /// Ignores the range: 200 and the whole file from the start.
    WholeFile,
    /// Serves every range in full and keeps the connection for the next request, unless the
    /// client asks to close it.
    KeepAlive,
}

impl Mood {
    fn pick(self, i: usize) -> Mood {
        match self {
            Mood::GoneAfter(n) if i >= n => Mood::GoneAfter(0),
            Mood::GoneAfter(_) => Mood::Good,
            Mood::ThenSilent(n) if i == 0 => Mood::Drops(n),
            Mood::ThenSilent(_) => Mood::Silent,
            Mood::Chaos(seed) => {
                let mut r = Rng::new(seed ^ (i as u64 + 1).wrapping_mul(0x2545_F491_4F6C_DD1D));
                match r.below(100) {
                    0..=29 => Mood::Good,
                    30..=49 => Mood::Drops(r.below(300 << 10)),
                    50..=59 => Mood::Stalls(r.below(200 << 10), 200 + r.below(1300) as u64),
                    60..=69 => Mood::Trickles(150 << 10 | r.below(400 << 10)),
                    70..=77 => Mood::Busy,
                    78..=85 => Mood::Hangs,
                    86..=94 => Mood::Late(100 + r.below(1400) as u64),
                    _ => Mood::WholeFile,
                }
            }
            m => m,
        }
    }
}

/// A request the server took.
#[derive(Clone, Copy, Debug)]
pub struct Asked {
    /// The first byte asked for.
    pub from: u64,
    /// It carried an `Authorization` header.
    pub key: bool,
}

pub struct Server {
    pub url: String,
    /// Connections taken so far.
    pub connections: Arc<Mutex<usize>>,
    /// Every request, in order.
    pub asked: Arc<Mutex<Vec<Asked>>>,
    /// While set, every new connection gets this mood instead, and the ones open are cut: an
    /// outage (Hangs, Busy) or the file going away (GoneAfter(0)) mid-film.
    pub fault: Arc<Mutex<Option<Mood>>>,
}

impl Server {
    pub fn fault(&self, m: Option<Mood>) {
        *self.fault.lock().unwrap() = m;
    }
}

/// Serves `body` at http://127.0.0.1:<port>/clip with byte ranges.
pub fn serve(body: Arc<dyn Body>, mood: Mood) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/clip", l.local_addr().unwrap());
    let connections = Arc::new(Mutex::new(0));
    let fault: Arc<Mutex<Option<Mood>>> = Arc::default();
    let asked: Arc<Mutex<Vec<Asked>>> = Arc::default();
    let (count, f, log) = (connections.clone(), fault.clone(), asked.clone());
    std::thread::spawn(move || {
        for (i, s) in l.incoming().flatten().enumerate() {
            *count.lock().unwrap() += 1;
            let b = body.clone();
            let mood = f.lock().unwrap().map_or(mood.pick(i), |m| m.pick(0));
            let (f, log) = (f.clone(), log.clone());
            std::thread::spawn(move || {
                let keep = matches!(mood, Mood::KeepAlive);
                while answer(&s, &*b, mood, &f, &log) && keep {}
                let _ = s.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    Server {
        url,
        connections,
        asked,
        fault,
    }
}

/// Answers one request; true when it was served in full and the client may send another.
fn answer(
    s: &TcpStream,
    body: &dyn Body,
    mood: Mood,
    fault: &Mutex<Option<Mood>>,
    log: &Mutex<Vec<Asked>>,
) -> bool {
    let _ = s.set_nodelay(true);
    let len = body.len();
    let mut r = BufReader::new(s);
    let mut range = None;
    let mut key = false;
    let mut close = false;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return false;
        }
        let l = line.trim_end().to_ascii_lowercase();
        if l.is_empty() {
            break;
        }
        key |= l.starts_with("authorization:");
        close |= l == "connection: close";
        if let Some(v) = l.strip_prefix("range: bytes=") {
            let (a, b) = v.split_once('-').unwrap();
            let a: u64 = a.parse().unwrap();
            let b: u64 = b.parse().unwrap_or(len - 1).min(len - 1);
            range = Some((a, b));
        }
    }
    log.lock().unwrap().push(Asked {
        from: range.map_or(0, |r: (u64, u64)| r.0),
        key,
    });
    let mut w = s;
    match mood {
        Mood::Silent => {
            std::thread::sleep(Duration::from_secs(30));
            return false;
        }
        Mood::Hangs => return false,
        Mood::GoneAfter(_) => {
            let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return false;
        }
        Mood::Busy => {
            let _ = w.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
            return false;
        }
        Mood::Late(ms) => std::thread::sleep(Duration::from_millis(ms)),
        _ => {}
    }
    let (a, b) = match (mood, range) {
        (Mood::WholeFile, _) | (_, None) => (0, len - 1),
        (_, Some(r)) => r,
    };
    if a >= len {
        let _ = w.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n");
        return false;
    }
    let head = if range.is_some() && !matches!(mood, Mood::WholeFile) {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{len}\r\nAccept-Ranges: bytes\r\n\r\n",
            b - a + 1,
        )
    } else {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\n\r\n")
    };
    if w.write_all(head.as_bytes()).is_err() {
        return false;
    }
    let total = b - a + 1;
    let cut = match mood {
        Mood::Drops(n) => (n as u64).min(total),
        _ => total,
    };
    let chunk = match mood {
        Mood::Trickles(_) => 4 << 10,
        _ => 16 << 10,
    };
    let mut buf = vec![0u8; chunk];
    let mut sent = 0u64;
    let mut stalled = false;
    let faulty = fault.lock().unwrap().is_some();
    while sent < cut {
        if !faulty && fault.lock().unwrap().is_some() {
            break;
        }
        if let Mood::Stalls(at, ms) = mood {
            if !stalled && sent >= at as u64 {
                stalled = true;
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
        let n = (cut - sent).min(chunk as u64) as usize;
        body.fill(a + sent, &mut buf[..n]);
        if w.write_all(&buf[..n]).is_err() {
            return false;
        }
        sent += n as u64;
        if let Mood::Trickles(rate) = mood {
            std::thread::sleep(Duration::from_micros(n as u64 * 1_000_000 / rate as u64));
        }
    }
    sent == total && !close
}

/// Bytes whose value says where they are, so a wrong offset can't go unnoticed.
pub fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8).collect()
}

pub fn small_cache() -> HttpOptions {
    HttpOptions {
        cache: 1 << 20,
        read_ahead: 256 << 10,
        block: 64 << 10,
        read_timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    }
}
