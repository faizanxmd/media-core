//! Shared simulated player harness for integration tests.
#![allow(dead_code)]

use coreplayer::engine::{Event, Options, Phase, Player, Prewarm};
use coreplayer::sim::{SimConfig, SimPlatform, World};
use coreplayer::Us;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MKV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv");
pub const MP4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mp4");
pub const DUAL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dual.mkv");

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

pub fn sim() -> Arc<SimPlatform> {
    Arc::new(SimPlatform::new(SimConfig::default()))
}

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

    pub fn shown_between(&self, from: Us, to: Us) -> usize {
        self.world
            .lock()
            .unwrap()
            .shown
            .iter()
            .filter(|(p, _)| (from..to).contains(p))
            .count()
    }

    pub fn last_shown(&self) -> Option<Us> {
        self.world.lock().unwrap().shown.iter().map(|s| s.0).max()
    }

    pub fn last_heard(&self) -> Us {
        self.world
            .lock()
            .unwrap()
            .heard
            .last()
            .map_or(Us::ZERO, |h| h.1)
    }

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

    pub fn close(&mut self) -> Duration {
        let t = Instant::now();
        drop(self.player.take());
        t.elapsed()
    }
}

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
    Good,
    KeepAlive,
}

#[derive(Clone, Copy, Debug)]
pub struct Asked {
    pub from: u64,
    pub key: bool,
}

pub struct Server {
    pub url: String,
    pub connections: Arc<Mutex<usize>>,
    pub asked: Arc<Mutex<Vec<Asked>>>,
}

pub fn serve(body: Arc<dyn Body>, mood: Mood) -> Server {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/clip", l.local_addr().unwrap());
    let connections = Arc::new(Mutex::new(0));
    let asked: Arc<Mutex<Vec<Asked>>> = Arc::default();
    let (count, log) = (connections.clone(), asked.clone());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            *count.lock().unwrap() += 1;
            let (b, log) = (body.clone(), log.clone());
            std::thread::spawn(move || {
                let keep = matches!(mood, Mood::KeepAlive);
                let answer = |s: &TcpStream| -> bool {
                    let _ = s.set_nodelay(true);
                    let len = b.len();
                    let mut r = BufReader::new(s);
                    let (mut range, mut key, mut close) = (None, false, false);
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
                            let (a, end) = v.split_once('-').unwrap();
                            let a: u64 = a.parse().unwrap();
                            let end: u64 = end.parse().unwrap_or(len - 1).min(len - 1);
                            range = Some((a, end));
                        }
                    }
                    log.lock().unwrap().push(Asked {
                        from: range.map_or(0, |r| r.0),
                        key,
                    });
                    let (a, end) = range.unwrap_or((0, len - 1));
                    let mut w = s;
                    let head = if range.is_some() {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{end}/{len}\r\nAccept-Ranges: bytes\r\n\r\n",
                            end - a + 1
                        )
                    } else {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\n\r\n")
                    };
                    if w.write_all(head.as_bytes()).is_err() {
                        return false;
                    }
                    let mut buf = vec![0u8; 16 << 10];
                    let (mut sent, total) = (0u64, end - a + 1);
                    while sent < total {
                        let n = (total - sent).min(buf.len() as u64) as usize;
                        b.fill(a + sent, &mut buf[..n]);
                        if w.write_all(&buf[..n]).is_err() {
                            return false;
                        }
                        sent += n as u64;
                    }
                    !close
                };
                while answer(&s) && keep {}
                let _ = s.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    Server {
        url,
        connections,
        asked,
    }
}
