//! The pretend TorBox: its account API and the servers films come from, on this computer. All
//! its connections share one home line, and it can go silent, answer "busy" or lose speed to
//! the rest of the house when told to. The line itself can go dead too.

use crate::film::Film;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// The home line, and the most one connection to TorBox brings (a guess: not measured yet).
pub const LINE_MBPS: f64 = 100.0;
pub const CONNECTION_MBPS: f64 = 60.0;
/// Before a new connection's first byte, and before a used one's (seen from the server).
const FIRST: Duration = Duration::from_millis(300);
const AGAIN: Duration = Duration::from_millis(20);
/// Before the account API answers (a guess).
const API: Duration = Duration::from_millis(300);
const PART: usize = 32 << 10;
/// A server asked more often than this within a minute shuts the home out for an hour. (Someone
/// measured it; TorBox doesn't say so.)
const MOST_IN_A_MINUTE: usize = 300;

pub struct TorBox {
    pub api: SocketAddr,
    /// The home's router, which tells how much comes in.
    pub router: SocketAddr,
    weather: Arc<Weather>,
}

struct Weather {
    films: Vec<Arc<Film>>,
    line_free: Mutex<Instant>,
    mbps: f64,
    connection_mbps: f64,
    silent_until: Mutex<Instant>,
    busy_until: Mutex<Instant>,
    /// When the line last went dead, and until when.
    down: Mutex<(Instant, Instant)>,
    /// The server films came from so far never answers again; new links lead to another one.
    first_is_dead: AtomicBool,
    /// Connections made to the servers films come from.
    connections: AtomicU64,
    /// When the first server and the others were asked for something in the last minute.
    asked: [Mutex<VecDeque<Instant>>; 2],
    /// The most that one of them was asked within a minute.
    most_asked: AtomicUsize,
    sent: AtomicU64,
    /// Everything that came in from the internet, as the router counts it.
    came_in: AtomicU64,
    closed: AtomicBool,
}

impl TorBox {
    /// Torrent `n + 1` holds film `n`, as its file 3.
    pub fn open(films: Vec<Arc<Film>>, mbps: f64, connection_mbps: f64) -> TorBox {
        let now = Instant::now();
        let weather = Arc::new(Weather {
            films,
            line_free: Mutex::new(now),
            mbps,
            connection_mbps,
            silent_until: Mutex::new(now),
            busy_until: Mutex::new(now),
            down: Mutex::new((now, now)),
            first_is_dead: AtomicBool::new(false),
            connections: AtomicU64::new(0),
            asked: Default::default(),
            most_asked: AtomicUsize::new(0),
            sent: AtomicU64::new(0),
            came_in: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let films_at =
            [true, false].map(|first| listen(weather.clone(), move |s, w| w.serve_film(s, first)));
        let api = listen(weather.clone(), move |s, w| w.serve_api(s, films_at));
        let router = listen(weather.clone(), |s, w| w.serve_router(s));
        TorBox {
            api,
            router,
            weather,
        }
    }

    /// From now on, for this long, not a byte: connections stay open and nothing comes.
    pub fn go_silent(&self, secs: f64) {
        *self.weather.silent_until.lock().unwrap() = after(secs);
    }

    /// From now on, for this long, the internet line is dead. Unlike after a silence, what was
    /// under way doesn't simply go on: see `Weather::back`.
    pub fn go_down(&self, secs: f64) {
        *self.weather.down.lock().unwrap() = (Instant::now(), after(secs));
    }

    /// From now on, for this long, every request is answered "busy" and open ones are cut.
    pub fn be_busy(&self, secs: f64) {
        *self.weather.busy_until.lock().unwrap() = after(secs);
    }

    /// The server the films come from stops answering, for good. A new link leads to another.
    pub fn lose_server(&self) {
        self.weather.first_is_dead.store(true, Relaxed);
    }

    /// The most requests one server got within a minute.
    pub fn most_asked(&self) -> usize {
        self.weather.most_asked.load(Relaxed)
    }

    pub fn connections(&self) -> u64 {
        self.weather.connections.load(Relaxed)
    }

    /// Somebody else at home wants `mbps` for `secs`. Returns what they got, and how long each
    /// thing they asked for stood in line, in ms.
    pub fn someone_else(&self, mbps: f64, secs: f64) -> (f64, f64) {
        let until = after(secs);
        // Two connections, as a phone playing a video has.
        let one = || {
            let (mut next, mut got) = (Instant::now(), 0);
            let mut stood = Duration::ZERO;
            while Instant::now() < until {
                let asked = Instant::now();
                self.weather.turn(PART);
                stood += asked.elapsed();
                self.weather.came_in.fetch_add(PART as u64, Relaxed);
                got += PART;
                // What comes late is made up for, but not more than a second of it.
                next += Duration::from_secs_f64(PART as f64 * 8.0 / 1e6 / (mbps / 2.0));
                next = next.max(Instant::now() - Duration::from_secs(1));
                sleep(next.saturating_duration_since(Instant::now()));
            }
            (got, stood.as_secs_f64())
        };
        let (got, stood) = std::thread::scope(|s| {
            let other = s.spawn(one);
            let (a, b) = (one(), other.join().unwrap());
            (a.0 + b.0, a.1 + b.1)
        });
        let parts = (got / PART).max(1) as f64;
        (got as f64 * 8.0 / 1e6 / secs, stood * 1000.0 / parts)
    }

    pub fn close(&self) {
        self.weather.closed.store(true, Relaxed);
    }

    pub fn sent(&self) -> u64 {
        self.weather.sent.load(Relaxed)
    }
}

fn after(secs: f64) -> Instant {
    Instant::now() + Duration::from_secs_f64(secs)
}

fn listen(
    w: Arc<Weather>,
    serve: impl Fn(TcpStream, &Weather) + Send + Sync + 'static,
) -> SocketAddr {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = ln.local_addr().unwrap();
    ln.set_nonblocking(true).unwrap();
    let serve = Arc::new(serve);
    std::thread::spawn(move || {
        while !w.closed.load(Relaxed) {
            let Ok((s, _)) = ln.accept() else {
                sleep(Duration::from_millis(2));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            let (w, serve) = (w.clone(), serve.clone());
            std::thread::spawn(move || serve(s, &w));
        }
    });
    at
}

/// The first byte asked for, and the last when the request says.
type Range = (u64, Option<u64>);

/// The next request on a connection: its path, and the byte range asked for.
fn request(r: &mut BufReader<TcpStream>) -> Option<(String, Option<Range>)> {
    let mut line = String::new();
    r.read_line(&mut line).ok().filter(|n| *n > 0)?;
    let path = line.split_whitespace().nth(1)?.to_string();
    let mut range = None;
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).ok()? == 0 {
            return None;
        }
        if l == "\r\n" {
            return Some((path, range));
        }
        if let Some(v) = l.to_ascii_lowercase().strip_prefix("range: bytes=") {
            let (a, b) = v.trim().split_once('-')?;
            range = Some((a.parse().ok()?, b.parse().ok()));
        }
    }
}

impl Weather {
    /// When a connection made at `born` works again after the line was dead. Both ends try
    /// again after ever longer waits, so it stays dead for a while longer than the line: from
    /// 0.2 s, doubling, when it was open already; from 1 s when it was being made.
    fn back(&self, born: Instant) -> Instant {
        let (from, until) = *self.down.lock().unwrap();
        if born >= until {
            return born;
        }
        let (mut at, mut wait) = if born < from {
            (from, 0.2)
        } else {
            (born, 1.0)
        };
        while at < until {
            at += Duration::from_secs_f64(wait);
            wait *= 2.0;
        }
        at
    }

    /// Waits out a silence, or a dead line; on a dead server, for ever.
    fn quiet(&self, born: Instant, first: bool) {
        loop {
            let dead = first && self.first_is_dead.load(Relaxed);
            let until = (*self.silent_until.lock().unwrap()).max(self.back(born));
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() && !dead || self.closed.load(Relaxed) {
                return;
            }
            let most = Duration::from_millis(100);
            sleep(if dead { most } else { left.min(most) });
        }
    }

    fn busy(&self) -> bool {
        Instant::now() < *self.busy_until.lock().unwrap()
    }

    /// Waits for this many bytes' turn on the shared home line.
    fn turn(&self, bytes: usize) {
        let took = Duration::from_secs_f64(bytes as f64 * 8.0 / 1e6 / self.mbps);
        let until = {
            let mut free = self.line_free.lock().unwrap();
            *free = (*free).max(Instant::now()) + took;
            *free
        };
        sleep(until.saturating_duration_since(Instant::now()));
    }

    /// Counts a request. True when the server has had enough of us.
    fn too_many(&self, first: bool) -> bool {
        let mut asked = self.asked[usize::from(!first)].lock().unwrap();
        let minute = Duration::from_secs(60);
        if asked.len() <= MOST_IN_A_MINUTE {
            asked.retain(|t| t.elapsed() < minute);
            asked.push_back(Instant::now());
            self.most_asked.fetch_max(asked.len(), Relaxed);
        }
        asked.len() > MOST_IN_A_MINUTE
    }

    fn serve_film(&self, mut out: TcpStream, first: bool) {
        self.connections.fetch_add(1, Relaxed);
        let _ = out.set_nodelay(true);
        let mut r = BufReader::new(out.try_clone().unwrap());
        let mut wait = FIRST;
        let born = Instant::now();
        while let Some((path, range)) = request(&mut r) {
            if self.too_many(first) {
                return;
            }
            sleep(std::mem::replace(&mut wait, AGAIN));
            self.quiet(born, first);
            if self.busy() {
                let _ = out.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            let n: usize = path.trim_start_matches("/film/").parse().unwrap();
            let film = &self.films[n];
            let (from, to) = range.unwrap_or((0, None));
            if from >= film.bytes {
                let _ = out
                    .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let to = to.unwrap_or(u64::MAX).min(film.bytes - 1);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{to}/{}\r\n\r\n",
                to - from + 1,
                film.bytes
            );
            if out.write_all(head.as_bytes()).is_err()
                || !self.send(film, from..to + 1, (born, first), &mut out)
            {
                return;
            }
        }
    }

    fn send(
        &self,
        film: &Film,
        bytes: std::ops::Range<u64>,
        (born, first): (Instant, bool),
        out: &mut TcpStream,
    ) -> bool {
        let (mut at, end) = (bytes.start, bytes.end);
        let mut buf = vec![0u8; PART];
        let mut mine = Instant::now();
        while at < end {
            self.quiet(born, first);
            if self.busy() || self.closed.load(Relaxed) {
                return false;
            }
            let n = (end - at).min(PART as u64) as usize;
            film.fill(at, &mut buf[..n]);
            self.turn(n);
            let took = Duration::from_secs_f64(n as f64 * 8.0 / 1e6 / self.connection_mbps);
            mine = mine.max(Instant::now() - took) + took;
            sleep(mine.saturating_duration_since(Instant::now()));
            if out.write_all(&buf[..n]).is_err() {
                return false;
            }
            self.sent.fetch_add(n as u64, Relaxed);
            // A film's bytes come wrapped: headers and encryption.
            self.came_in.fetch_add(n as u64 * 105 / 100, Relaxed);
            at += n as u64;
        }
        true
    }

    fn serve_router(&self, mut out: TcpStream) {
        let mut r = BufReader::new(out.try_clone().unwrap());
        let Some((path, _)) = request(&mut r) else {
            return;
        };
        let body = if path == "/about" {
            "<service><serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType><controlURL>/count</controlURL></service>".to_string()
        } else {
            let count = self.came_in.load(Relaxed) as u32;
            format!("<NewTotalBytesReceived>{count}</NewTotalBytesReceived>")
        };
        // Reads the question to its end, or closing would cut the answer off.
        let _ = out.set_read_timeout(Some(Duration::from_millis(20)));
        let _ = r.read_to_end(&mut Vec::new());
        let _ = write!(out, "HTTP/1.1 200 OK\r\n\r\n{body}");
    }

    fn serve_api(&self, mut out: TcpStream, films_at: [SocketAddr; 2]) {
        let mut r = BufReader::new(out.try_clone().unwrap());
        let Some((path, _)) = request(&mut r) else {
            return;
        };
        sleep(API);
        let asked = |k: &str| {
            path.split(['?', '&'])
                .find_map(|p| p.strip_prefix(k))
                .and_then(|v| v.parse::<usize>().ok())
        };
        let torrent = |n: usize| {
            let (name, size) = (
                format!("Made.Up.Film.{}.2021.2160p.WEB-DL", n + 1),
                self.films[n].bytes,
            );
            format!(
                r#"{{"id":{id},"name":"{name}","hash":"{id:040x}","size":{size},"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":3,"name":"{name}/{name}.mkv","short_name":"{name}.mkv","size":{size}}}]}}"#,
                id = n + 1
            )
        };
        let data = if path.contains("/requestdl") {
            format!(
                r#""http://{}/film/{}""#,
                films_at[usize::from(self.first_is_dead.load(Relaxed))],
                asked("torrent_id=").unwrap() - 1
            )
        } else if let Some(id) = asked("id=") {
            torrent(id - 1)
        } else {
            let all: Vec<String> = (0..self.films.len()).map(torrent).collect();
            format!("[{}]", all.join(","))
        };
        let body = format!(r#"{{"success":true,"data":{data}}}"#);
        let _ = write!(
            out,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}
