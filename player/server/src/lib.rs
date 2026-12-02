//! core-engine: Media Core's packet streaming server (`core://`, protocol in
//! `coreplayer::stream::proto`).
//!
//! It opens library files with Core Player's own demuxers and sends the player only the
//! packets of the tracks it plays, in order, each stamped with the seek it belongs to. Per
//! connection, one thread reads the player's requests and another sends: a seek is seen
//! between any two packets, so it never waits behind the rest of a stream.
//!
//! Only a small window of packets is ever in flight (`flow`): the player acknowledges what it
//! receives, and the server sends ahead of that by about the path's bandwidth-delay product,
//! so a seek never queues behind megabytes of stale packets in TCP's buffers.
//!
//! Films stay warm in a small cache (`media::Cache`): a parsed film is forked for each new
//! connection, so opening one again reads nothing from disk, and `Handle::warm` parses a film
//! ahead of the player asking for it.
//! Sound tracks in files beside a film (`Film.mc.en.stereo.m4a`) are offered as more tracks
//! of the film and merged into its stream in time order.

pub mod flow;
pub mod media;

use coreplayer::media::TrackId;
use coreplayer::stream::proto::{self, ClientMsg, ErrCode, ServerMsg};
use coreplayer::{Error, Result, Us};
use media::{Cache, Media, Warmth};
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a new connection may take to say hello and name its file.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Small packets (sound, subtitles) are gathered up to this before going to the socket; a
/// picture is usually bigger and goes straight through. Whatever is gathered goes out before
/// the sender waits for anything.
const WRITE_BUFFER: usize = 16 << 10;

#[derive(Clone, Debug)]
pub struct Config {
    /// The library: every path a player asks for is inside it.
    pub root: PathBuf,
    /// When set, a player must send `Bearer <token>`.
    pub token: Option<String>,
    /// Films whose manifest is kept warm.
    pub cache_films: usize,
    /// Opened copies of each film kept ready for the next connection.
    pub idle_per_film: usize,
    /// Bounds on how much each connection keeps in flight.
    pub window: flow::Window,
}

impl Config {
    pub fn new(root: impl Into<PathBuf>) -> Config {
        Config {
            root: root.into(),
            token: None,
            cache_films: 64,
            idle_per_film: 2,
            window: flow::Window::default(),
        }
    }
}

/// Counts for tests, benchmarks and logs.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub connections: u64,
    pub bytes_out: u64,
    pub packets_out: u64,
    /// Packets and bytes sent, by track.
    pub by_track: HashMap<TrackId, (u64, u64)>,
    pub opens_hot: u64,
    /// Opens served by forking a film already parsed (no disk reads for its header).
    pub opens_forked: u64,
    pub opens_cold: u64,
    pub refused: u64,
    /// Seeks and scrubs served.
    pub seeks: u64,
    pub scrubs: u64,
    /// Times a connection stopped sending to wait for the player's ACK.
    pub window_waits: u64,
    /// The most any connection has had written and not acknowledged.
    pub max_in_flight: u64,
}

struct Shared {
    root: PathBuf,
    token: Option<String>,
    cache: Cache,
    window: flow::Window,
    stats: Mutex<Stats>,
    /// Open connections, to cut them off.
    conns: Mutex<HashMap<u64, TcpStream>>,
    next: AtomicU64,
    stop: AtomicBool,
    log: bool,
}

impl Shared {
    fn stats(&self) -> MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn conns(&self) -> MutexGuard<'_, HashMap<u64, TcpStream>> {
        self.conns.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub struct Server {
    listener: TcpListener,
    shared: Arc<Shared>,
}

/// A running server: its address, stats, and a way to stop it.
#[derive(Clone)]
pub struct Handle {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

impl Server {
    pub fn bind(addr: impl ToSocketAddrs, cfg: Config) -> std::io::Result<Server> {
        let root = cfg.root.canonicalize()?;
        if !root.is_dir() {
            return Err(std::io::Error::other(format!(
                "{} is not a folder",
                root.display()
            )));
        }
        let listener = TcpListener::bind(addr)?;
        Ok(Server {
            listener,
            shared: Arc::new(Shared {
                root,
                token: cfg.token.filter(|t| !t.is_empty()),
                cache: Cache::new(cfg.cache_films, cfg.idle_per_film),
                window: cfg.window.sane(),
                stats: Mutex::default(),
                conns: Mutex::default(),
                next: AtomicU64::new(0),
                stop: AtomicBool::new(false),
                log: false,
            }),
        })
    }

    /// Logs each connection to stderr (the command-line server does).
    pub fn logging(mut self) -> Server {
        if let Some(s) = Arc::get_mut(&mut self.shared) {
            s.log = true;
        }
        self
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("a bound listener")
    }

    pub fn handle(&self) -> Handle {
        Handle {
            addr: self.local_addr(),
            shared: self.shared.clone(),
        }
    }

    /// Serves until `Handle::shutdown`.
    pub fn run(self) {
        for s in self.listener.incoming() {
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            let Ok(s) = s else { continue };
            let shared = self.shared.clone();
            let _ = std::thread::Builder::new()
                .name("core-engine-conn".into())
                .spawn(move || connection(shared, s));
        }
    }

    /// Serves on a thread of its own.
    pub fn spawn(self) -> Handle {
        let h = self.handle();
        std::thread::Builder::new()
            .name("core-engine-accept".into())
            .spawn(move || self.run())
            .expect("a thread");
        h
    }
}

impl Handle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The `core://` address of a file under the root (`path` relative, `/`-separated).
    pub fn url(&self, path: &str) -> String {
        let mut out = format!("core://{}/", self.addr);
        for b in path.trim_start_matches('/').bytes() {
            if b.is_ascii_alphanumeric() || b"/-_.~()".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    pub fn stats(&self) -> Stats {
        self.shared.stats().clone()
    }

    /// Connections open now.
    pub fn open_connections(&self) -> usize {
        self.shared.conns().len()
    }

    /// Films in the warm cache.
    pub fn cached_films(&self) -> usize {
        self.shared.cache.len()
    }

    /// Parses `path` (relative to the root) now, so the player's open of it finds it ready:
    /// for a title the player is about to start (it's selected, or next in a series).
    pub fn warm(&self, path: &str) -> Result<()> {
        let film = resolve(&self.shared.root, path)?;
        self.shared.cache.warm(&film)
    }

    /// Cuts every open connection, as a network outage would.
    pub fn drop_connections(&self) {
        for s in self.shared.conns().values() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Stops accepting and cuts every connection.
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.drop_connections();
        // Wake the accept loop.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

/// `a == b` in time that doesn't depend on where they differ.
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8 | u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0xff);
    }
    diff == 0
}

/// The file `asked` names under `root`, refusing anything that would leave it: `..`, an
/// absolute path, or a link pointing outside.
pub fn resolve(root: &Path, asked: &str) -> Result<PathBuf> {
    let refuse = || Error::Refused("no such file".into());
    if asked.contains('\0') || asked.contains('\\') {
        return Err(refuse());
    }
    let mut p = root.to_path_buf();
    for c in Path::new(asked.trim_start_matches('/')).components() {
        match c {
            Component::Normal(n) => p.push(n),
            Component::CurDir => {}
            _ => return Err(refuse()),
        }
    }
    let real = p.canonicalize().map_err(|_| refuse())?;
    if !real.starts_with(root) || !real.is_file() {
        return Err(refuse());
    }
    Ok(real)
}

/// What the request reader hands the sender.
#[derive(Default)]
struct Requests {
    /// Only the latest seek or scrub matters (true: a scrub).
    seek: Option<(u64, Us, bool)>,
    select: Option<Vec<TrackId>>,
    /// The player's latest ACK, and when it came in.
    ack: Option<(u64, Instant)>,
    closed: bool,
}

impl Requests {
    fn asked(&self) -> bool {
        self.seek.is_some() || self.select.is_some() || self.closed
    }
}

struct Inbox {
    m: Mutex<Requests>,
    cv: Condvar,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, Requests> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn connection(shared: Arc<Shared>, sock: TcpStream) {
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    if let Ok(c) = sock.try_clone() {
        shared.conns().insert(id, c);
    }
    shared.stats().connections += 1;
    let peer = sock.peer_addr().ok();
    let res = serve(&shared, &sock);
    if shared.log {
        match &res {
            Ok(()) => eprintln!("core-engine: {peer:?} done"),
            Err(e) => eprintln!("core-engine: {peer:?} {e}"),
        }
    }
    shared.conns().remove(&id);
    let _ = sock.shutdown(Shutdown::Both);
}

fn serve(shared: &Arc<Shared>, sock: &TcpStream) -> Result<()> {
    sock.set_nodelay(true)?;
    sock.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let mut r = BufReader::new(sock.try_clone()?);
    let mut w = BufWriter::with_capacity(WRITE_BUFFER, sock.try_clone()?);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != proto::MAGIC {
        return Err(Error::malformed("not a core-stream client"));
    }
    w.write_all(proto::MAGIC)?;
    let (path, auth) = match proto::read_client(&mut r)? {
        ClientMsg::Open { path, auth } => (path, auth),
        _ => return Err(Error::malformed("expected OPEN")),
    };
    let refuse = |w: &mut BufWriter<TcpStream>, e: Error| -> Result<()> {
        shared.stats().refused += 1;
        proto::write_server(
            w,
            &ServerMsg::Error {
                gen: 0,
                code: ErrCode::from_error(&e),
                message: e.to_string(),
            },
        )?;
        w.flush()?;
        Err(e)
    };
    if let Some(t) = &shared.token {
        let want = format!("Bearer {t}");
        if !same_secret(auth.as_bytes(), want.as_bytes()) {
            return refuse(&mut w, Error::Refused("not allowed".into()));
        }
    }
    let film = match resolve(&shared.root, &path) {
        Ok(f) => f,
        Err(e) => return refuse(&mut w, e),
    };
    let (mut media, warmth) = match shared.cache.take(&film) {
        Ok(m) => m,
        Err(e) => return refuse(&mut w, e),
    };
    match warmth {
        Warmth::Hot => shared.stats().opens_hot += 1,
        Warmth::Forked => shared.stats().opens_forked += 1,
        Warmth::Cold => shared.stats().opens_cold += 1,
    }
    let manifest = media.manifest.clone();
    let n = proto::write_server(
        &mut w,
        &ServerMsg::Manifest {
            info: manifest.info.clone(),
            keyframes: manifest.keyframes.clone(),
        },
    )?;
    w.flush()?;
    shared.stats().bytes_out += n as u64 + 4;
    sock.set_read_timeout(None)?;

    let inbox = Arc::new(Inbox {
        m: Mutex::default(),
        cv: Condvar::new(),
    });
    let reader = {
        let inbox = inbox.clone();
        std::thread::Builder::new()
            .name("core-engine-requests".into())
            .spawn(move || requests(r, &inbox))
            .map_err(Error::Io)?
    };
    let res = send(shared, &mut w, &mut media, &inbox);
    // The request reader ends with the socket.
    let _ = sock.shutdown(Shutdown::Both);
    let _ = reader.join();
    // `send` fails only on the socket (the player left mid-write); the film itself is fine.
    // A film that can't go back to its start is dropped by `give_back`.
    shared.cache.give_back(media);
    res
}

/// Reads the player's requests until it closes or the connection breaks.
fn requests(mut r: BufReader<TcpStream>, inbox: &Inbox) {
    loop {
        let msg = proto::read_client(&mut r);
        let mut q = inbox.lock();
        match msg {
            Ok(ClientMsg::Seek { gen, to }) => q.seek = Some((gen, to, false)),
            Ok(ClientMsg::Scrub { gen, to }) => q.seek = Some((gen, to, true)),
            Ok(ClientMsg::Select { tracks }) => q.select = Some(tracks),
            Ok(ClientMsg::Ack { received }) => {
                let newer = q.ack.is_none_or(|(r, _)| received > r);
                if newer {
                    q.ack = Some((received, Instant::now()));
                }
            }
            Ok(ClientMsg::Open { .. }) | Ok(ClientMsg::Close) | Err(_) => {
                q.closed = true;
                inbox.cv.notify_all();
                return;
            }
        }
        inbox.cv.notify_all();
    }
}

/// Streams packets, looking at the inbox between every two, and only while the window has
/// room (`flow`).
fn send(
    shared: &Shared,
    w: &mut BufWriter<TcpStream>,
    media: &mut Media,
    inbox: &Inbox,
) -> Result<()> {
    let mut gen = 0u64;
    let mut streaming = false;
    let mut flow = flow::Flow::new(shared.window, Instant::now());
    // Counted locally, added to the shared stats now and then.
    let mut local = Stats::default();
    let flush_stats = |local: &mut Stats| {
        let mut s = shared.stats();
        s.bytes_out += local.bytes_out;
        s.packets_out += local.packets_out;
        s.window_waits += local.window_waits;
        s.seeks += local.seeks;
        s.scrubs += local.scrubs;
        s.max_in_flight = s.max_in_flight.max(local.max_in_flight);
        for (t, (p, b)) in local.by_track.drain() {
            let e = s.by_track.entry(t).or_default();
            e.0 += p;
            e.1 += b;
        }
        local.bytes_out = 0;
        local.packets_out = 0;
        local.window_waits = 0;
        local.seeks = 0;
        local.scrubs = 0;
    };
    let res = (|| -> Result<()> {
        loop {
            let (seek, select) = {
                let mut q = inbox.lock();
                if let Some((n, at)) = q.ack.take() {
                    flow.ack(n, at);
                }
                let blocked = streaming && !flow.open();
                if !q.asked() && (!streaming || blocked) {
                    // Nothing to send, or no room: what is gathered goes out (the player
                    // can't acknowledge bytes still here), then wait for a request or an ACK.
                    drop(q);
                    w.flush()?;
                    if blocked {
                        local.window_waits += 1;
                    }
                    flush_stats(&mut local);
                    q = inbox.lock();
                    while !q.asked() && (!blocked || q.ack.is_none()) {
                        q = inbox.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                    }
                    if !q.asked() {
                        continue; // an ACK: room again, perhaps
                    }
                }
                if q.closed {
                    drop(q);
                    w.flush()?;
                    return Ok(());
                }
                (q.seek.take(), q.select.take())
            };
            if let Some(tracks) = select {
                media.select(&tracks);
            }
            if let Some((g, to, true)) = seek {
                gen = g;
                local.scrubs += 1;
                // The answer and its one picture go at once, whatever the window says, and
                // then nothing: the player is still dragging, or will seek when it lets go.
                streaming = false;
                match media.scrub(to) {
                    Ok((kf, frame)) => {
                        let msg = ServerMsg::SeekOk { gen, keyframe: kf };
                        let mut n = proto::write_server(w, &msg)? as u64;
                        match frame {
                            Some(p) => {
                                let m = proto::write_packet(w, gen, &p)? as u64;
                                local.packets_out += 1;
                                let e = local.by_track.entry(p.track).or_default();
                                e.0 += 1;
                                e.1 += m;
                                n += m;
                            }
                            None => n += proto::write_server(w, &ServerMsg::Eof { gen })? as u64,
                        }
                        w.flush()?;
                        flow.sent_bytes(n, Instant::now());
                        local.max_in_flight = local.max_in_flight.max(flow.in_flight());
                        local.bytes_out += n;
                    }
                    Err(e) => error(w, gen, &e, &mut local, &mut flow)?,
                }
                flush_stats(&mut local);
                continue;
            }
            if let Some((g, to, _)) = seek {
                gen = g;
                local.seeks += 1;
                match media.seek(to) {
                    Ok(kf) => {
                        // The answer never waits for the window, and goes out at once.
                        let msg = ServerMsg::SeekOk { gen, keyframe: kf };
                        let n = proto::write_server(w, &msg)? as u64;
                        w.flush()?;
                        flow.sent_bytes(n, Instant::now());
                        local.bytes_out += n;
                        streaming = true;
                    }
                    Err(e) => {
                        error(w, gen, &e, &mut local, &mut flow)?;
                        streaming = false;
                    }
                }
                // Seeks are rare: counted where everyone sees them at once.
                flush_stats(&mut local);
                continue;
            }
            if !streaming || !flow.open() {
                continue;
            }
            match media.read() {
                Ok(p) => {
                    let n = proto::write_packet(w, gen, &p)? as u64;
                    flow.sent_bytes(n, Instant::now());
                    local.max_in_flight = local.max_in_flight.max(flow.in_flight());
                    local.bytes_out += n;
                    local.packets_out += 1;
                    let e = local.by_track.entry(p.track).or_default();
                    e.0 += 1;
                    e.1 += n;
                    if local.packets_out >= 256 {
                        flush_stats(&mut local);
                    }
                }
                Err(Error::Eof) => {
                    let n = proto::write_server(w, &ServerMsg::Eof { gen })? as u64;
                    flow.sent_bytes(n, Instant::now());
                    local.bytes_out += n;
                    streaming = false;
                }
                Err(e) => {
                    error(w, gen, &e, &mut local, &mut flow)?;
                    streaming = false;
                }
            }
        }
    })();
    flush_stats(&mut local);
    res
}

fn error(
    w: &mut BufWriter<TcpStream>,
    gen: u64,
    e: &Error,
    local: &mut Stats,
    flow: &mut flow::Flow,
) -> Result<()> {
    let n = proto::write_server(
        w,
        &ServerMsg::Error {
            gen,
            code: ErrCode::from_error(e),
            message: e.to_string(),
        },
    )? as u64;
    w.flush()?;
    flow.sent_bytes(n, Instant::now());
    local.bytes_out += n;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_compare_exactly() {
        assert!(same_secret(b"Bearer abc", b"Bearer abc"));
        assert!(!same_secret(b"Bearer abc", b"Bearer abd"));
        assert!(!same_secret(b"Bearer ab", b"Bearer abc"));
        assert!(!same_secret(b"", b"x"));
        assert!(same_secret(b"", b""));
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let dir = std::env::temp_dir().join(format!("core-engine-resolve-{}", std::process::id()));
        let root = dir.join("lib");
        std::fs::create_dir_all(root.join("Movies")).unwrap();
        std::fs::write(root.join("Movies/a.mkv"), b"x").unwrap();
        std::fs::write(dir.join("secret.txt"), b"x").unwrap();
        let root = root.canonicalize().unwrap();
        assert!(resolve(&root, "Movies/a.mkv").is_ok());
        assert!(resolve(&root, "/Movies/./a.mkv").is_ok());
        for bad in [
            "../secret.txt",
            "Movies/../../secret.txt",
            "Movies",
            "Movies/missing.mkv",
            "Movies/a.mkv\0",
            "..\\secret.txt",
        ] {
            assert!(
                matches!(resolve(&root, bad), Err(Error::Refused(_))),
                "{bad:?}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.txt"), root.join("link.mkv")).unwrap();
            assert!(resolve(&root, "link.mkv").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
