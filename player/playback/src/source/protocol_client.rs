//! The player's side of the Protocol: a `Demuxer` whose packets come from the server.
//!
//! One TCP connection stays open. A reader thread takes frames off it into a bounded queue,
//! dropping packets of an older seek (generation) or of a track no longer selected, so the
//! socket keeps draining while `seek` waits for its answer. `read` takes from the queue and
//! can be woken at any time (`interrupt`, `cancel`) without touching the socket.
//!
//! The reader thread also acknowledges what it takes off the socket (`ClientMsg::Ack`), which
//! is what lets the server send more: when the queue is full the reader stops, the ACKs stop,
//! and the server stops within one window, so nothing piles up in the network's buffers.
//!
//! When the connection drops, `read` fails with a transient `Error::Io`; the loader then seeks
//! back to where it was, and that seek opens a new connection first.

use super::coming::Coming;
use shared::bytes::{ByteSource, Halt, HttpOptions, SourceStats};
use shared::codec::Transform;
use shared::container::Demuxer;
use shared::error::{Error, Result};
use shared::media::{MediaInfo, Packet, TrackId};
use shared::protocol::{self, ClientMsg, ErrCode, ServerMsg};
use shared::time::Us;
use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Packets held between the socket and the loader: `HttpOptions::read_ahead` bytes (at least
/// this), and no more than `QUEUE_PACKETS`. Beyond that the reader thread waits, and TCP
/// itself holds the server back.
const QUEUE_MIN_BYTES: usize = 64 << 10;
const QUEUE_PACKETS: usize = 4096;
/// How often a waiting call looks at the halt flag (it is also woken directly).
const POLL: Duration = Duration::from_millis(25);
/// The first connection is tried again for this long (the server may be restarting).
const OPEN_RETRY_FOR: Duration = Duration::from_secs(8);
const READ_BUFFER: usize = 256 << 10;

/// What a request to the server asks for.
#[derive(Clone, PartialEq, Eq)]
enum SeekKind {
    Plain,
    Scrub,
    /// The pictures before the target nothing refers to may be left out.
    Exact,
    /// Only these tracks up to this file position, then every selected one (`Reread`).
    Reread(Vec<TrackId>, u64),
}

/// The connection's state, shared by the demuxer, its reader thread and the player (which
/// holds it as the film's `ByteSource`, for stats, `interrupt` and `cancel`).
pub struct ProtocolSource {
    s: Mutex<State>,
    cv: Condvar,
    /// The current connection's sending end, shared by the demuxer (requests) and the
    /// reader thread (ACKs) so their frames never interleave.
    out: Mutex<Out>,
    halt: Option<Arc<Halt>>,
    queue_bytes: usize,
}

struct State {
    queue: VecDeque<Packet>,
    queued: usize,
    /// After a REREAD: the old seek's stream, past where the player had read (`keep`), and the
    /// furthest file position in it. The server sends again only what is past that, so these
    /// go to the player once the re-read sound reaches it.
    kept: VecDeque<Packet>,
    kept_upto: u64,
    /// The bytes in `kept`: they count against the queue's budget, so a re-read can't hold
    /// more than the queue would.
    kept_bytes: usize,
    /// The old seek's generation whose packets are kept, and the tracks that are not (the new
    /// sound: it comes again from the re-read).
    keep: Option<(u64, Vec<TrackId>)>,
    /// The seek generation wanted: packets of any other are dropped.
    gen: u64,
    /// The tracks wanted, when selected.
    selected: Option<Vec<TrackId>>,
    /// The server's answer to the current seek.
    seek_ok: Option<(Us, bool)>,
    /// The current seek's stream has ended.
    eof: bool,
    /// The server reported this since the current seek.
    failed: Option<(ErrCode, String)>,
    /// What the server said last, when that was an error about the whole connection: why it
    /// closes it, if it does. A seek that crossed it on the way doesn't make it untrue.
    last_word: Option<(ErrCode, String)>,
    /// Bumped for every new connection; reader threads of older ones stop.
    epoch: u64,
    /// The current connection broke, and why.
    dead: Option<String>,
    /// The current connection, to cut it off.
    sock: Option<TcpStream>,
    cancelled: bool,
    interrupts: u64,
    /// When the last frame arrived.
    last_in: Instant,
    /// The server is waiting for the film itself.
    server_waits: bool,
    /// The film's own source doesn't answer, and up to where the server has the film.
    outage: Option<Us>,
    /// The server takes `ClientMsg::ViewerAt`.
    wants_viewer: bool,
    /// How fast the film comes, and how much of it must be here before it plays.
    coming: Coming,
    /// What comes for the current seek is the film as it plays, not one picture or one track.
    plain: bool,
    stats: SourceStats,
    rate_at: Instant,
    rate_bytes: u64,
}

/// Where requests go: the connection of `epoch`, while it's up.
#[derive(Default)]
struct Out {
    epoch: u64,
    sock: Option<TcpStream>,
}

impl ProtocolSource {
    fn new(halt: Option<Arc<Halt>>, queue_bytes: usize) -> ProtocolSource {
        let now = Instant::now();
        ProtocolSource {
            out: Mutex::new(Out::default()),
            s: Mutex::new(State {
                queue: VecDeque::new(),
                queued: 0,
                kept: VecDeque::new(),
                kept_upto: 0,
                kept_bytes: 0,
                keep: None,
                gen: 0,
                selected: None,
                seek_ok: None,
                eof: false,
                failed: None,
                last_word: None,
                epoch: 0,
                dead: None,
                sock: None,
                cancelled: false,
                interrupts: 0,
                last_in: now,
                server_waits: false,
                outage: None,
                wants_viewer: false,
                coming: Coming::default(),
                plain: false,
                stats: SourceStats::default(),
                rate_at: now,
                rate_bytes: 0,
            }),
            cv: Condvar::new(),
            halt,
            queue_bytes: queue_bytes.max(QUEUE_MIN_BYTES),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.s.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Sends one message on connection `epoch`; fails when that one is gone.
    fn write(&self, epoch: u64, m: &ClientMsg) -> Result<()> {
        let mut buf = Vec::with_capacity(32);
        protocol::write_client(&mut buf, m)?;
        let mut out = self.out.lock().unwrap_or_else(|p| p.into_inner());
        let sent = match out.sock.as_ref() {
            Some(mut s) if out.epoch == epoch => s.write_all(&buf),
            _ => return Err(Error::Io(std::io::Error::other("not connected"))),
        };
        sent.map_err(|e| {
            out.sock = None;
            Error::Io(e)
        })
    }

    /// Advice on whatever connection is open now. None open, or a write that fails, drops it:
    /// the reads find a broken connection as they would without it.
    fn advise(&self, m: &ClientMsg) {
        let epoch = self.out.lock().unwrap_or_else(|p| p.into_inner()).epoch;
        let _ = self.write(epoch, m);
    }

    /// Takes the sending end out of use (the connection broke, or is being replaced).
    fn unplug(&self) {
        self.out.lock().unwrap_or_else(|p| p.into_inner()).sock = None;
    }

    fn wait<'a>(&self, g: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        match self.cv.wait_timeout(g, POLL) {
            Ok((g, _)) => g,
            Err(p) => p.into_inner().0,
        }
    }

    fn stopped(&self, st: &State) -> bool {
        st.cancelled || self.halt.as_ref().is_some_and(|h| h.is_set())
    }

    /// Lets go of what is held but no longer wanted.
    fn keep_only(&self, wanted: impl Fn(&Packet) -> bool) {
        let mut st = self.lock();
        st.queue.retain(&wanted);
        st.kept.retain(&wanted);
        st.queued = st.queue.iter().map(|p| p.data.len()).sum();
        st.kept_bytes = st.kept.iter().map(|p| p.data.len()).sum();
        self.cv.notify_all();
    }

    /// Breaks the current connection (it went silent, or a write failed).
    fn kill(&self, st: &mut State, why: &str) {
        if let Some(s) = &st.sock {
            let _ = s.shutdown(Shutdown::Both);
        }
        if st.dead.is_none() {
            st.dead = Some(why.to_string());
        }
        self.cv.notify_all();
    }
}

impl State {
    fn count(&mut self, n: usize) {
        let now = Instant::now();
        self.last_in = now;
        self.stats.bytes_in += n as u64;
        self.coming.came(n, now);
        self.rate_bytes += n as u64;
        let span = now.duration_since(self.rate_at);
        if span >= Duration::from_millis(500) {
            self.stats.rate = (self.rate_bytes as f64 / span.as_secs_f64()) as u64;
            self.rate_at = now;
            self.rate_bytes = 0;
        }
    }

    /// The connection broke, or nothing came over it for too long.
    fn lost(&self, waiting_since: Instant, longest: Duration) -> Option<Error> {
        if let Some(why) = &self.dead {
            if let Some((code, m)) = &self.last_word {
                return Some(code.into_error(m.clone()));
            }
            let e = std::io::Error::other(format!("core-stream: {why}"));
            return Some(Error::Io(e));
        }
        let silent = waiting_since.max(self.last_in).elapsed() > longest;
        silent.then(|| Error::Io(std::io::ErrorKind::TimedOut.into()))
    }

    fn wants(&self, track: TrackId) -> bool {
        self.selected.as_ref().is_none_or(|s| s.contains(&track))
    }

    /// Saving `p` of the stream before a REREAD, when it is wanted and not re-read.
    fn keep_packet(&mut self, p: Packet) {
        let Some((_, only)) = &self.keep else { return };
        if only.contains(&p.track) || !self.wants(p.track) {
            return;
        }
        self.kept_upto = self.kept_upto.max(p.pos);
        self.kept_bytes += p.data.len();
        self.kept.push_back(p);
    }

    /// Lets go of the kept stream.
    fn clear_kept(&mut self) {
        self.kept.clear();
        self.kept_upto = 0;
        self.kept_bytes = 0;
    }

    /// The next kept packet, out of the count.
    fn pop_kept(&mut self) -> Option<Packet> {
        let p = self.kept.pop_front()?;
        self.kept_bytes -= p.data.len();
        Some(p)
    }
}

impl ByteSource for ProtocolSource {
    fn waits_upstream(&self) -> bool {
        self.lock().server_waits
    }
    fn outage(&self) -> Option<Us> {
        self.lock().outage
    }
    fn reserve(&self, from: Us) -> Option<Us> {
        self.lock().coming.reserve(from)
    }
    fn too_heavy(&self, from: Us) -> bool {
        self.lock().coming.too_heavy(from)
    }
    fn viewer_at(&self, at: Us, moving: bool) {
        if self.lock().wants_viewer {
            self.advise(&ClientMsg::ViewerAt { at, moving });
        }
    }
    fn len(&self) -> Option<u64> {
        None
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize> {
        Err(Error::unsupported(
            "a core:// source sends packets, not bytes",
        ))
    }
    fn cancel(&self) {
        let mut st = self.lock();
        st.cancelled = true;
        if let Some(s) = &st.sock {
            let _ = s.shutdown(Shutdown::Both);
        }
        self.cv.notify_all();
    }
    fn interrupt(&self) {
        self.lock().interrupts += 1;
        self.cv.notify_all();
    }
    fn stats(&self) -> SourceStats {
        let st = self.lock();
        let mut s = st.stats;
        if st.rate_at.elapsed() > Duration::from_secs(2) {
            s.rate = 0;
        }
        s.flat_out = st.coming.speed().unwrap_or(0.0) as u64;
        s.cached = st.queued as u64;
        s
    }
}

/// Packets of one file on a streaming server.
pub struct ProtocolDemuxer {
    src: Arc<ProtocolSource>,
    addr: String,
    path: String,
    auth: String,
    opts: HttpOptions,
    /// The tracks as the player takes them: the server's, with `transforms` made to them.
    info: MediaInfo,
    /// The first connection's manifest as the server sent it, unchanged: every reconnect
    /// must find the same file.
    manifest: MediaInfo,
    keyframes: Vec<Us>,
    /// The current connection (`State::epoch` it was given); None once it broke.
    conn: Option<u64>,
    gen: u64,
    selected: Option<Vec<TrackId>>,
    /// A seek was made on this connection (a read before one starts from the beginning).
    started: bool,
    /// The manifest arrived once: later connections are reconnects.
    opened: bool,
    /// The last request was a scrub: the server sent its one packet and stopped.
    scrubbed: bool,
    /// The current connection's server's `protocol::FEATURE_*` bits.
    features: u32,
    /// Tracks the server changes as it sends them; asked for again on every connection.
    transforms: Vec<(TrackId, Transform)>,
}

impl ProtocolDemuxer {
    /// Connects, opens the file and reads its manifest. A server that can't be reached is
    /// tried again for a few seconds; one that refuses fails at once.
    pub fn open(uri: &str, opts: HttpOptions) -> Result<ProtocolDemuxer> {
        let (addr, path) = super::parse_uri(uri)?;
        let auth = opts
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let src = Arc::new(ProtocolSource::new(opts.halt.clone(), opts.read_ahead));
        if let Some(h) = &opts.halt {
            let s: Arc<dyn ByteSource> = src.clone();
            h.watch_source(Arc::downgrade(&s));
        }
        let mut d = ProtocolDemuxer {
            src,
            addr,
            path,
            auth,
            opts,
            info: MediaInfo::default(),
            manifest: MediaInfo::default(),
            keyframes: Vec::new(),
            conn: None,
            gen: 0,
            selected: None,
            started: false,
            opened: false,
            scrubbed: false,
            features: 0,
            transforms: Vec::new(),
        };
        let since = Instant::now();
        let mut n = 0u32;
        loop {
            match d.connect() {
                Ok(()) => return Ok(d),
                Err(e) if e.is_transient() && since.elapsed() < OPEN_RETRY_FOR => {
                    n += 1;
                    let wait = Duration::from_millis((100u64 << n.min(4)).min(1600));
                    let until = Instant::now() + wait;
                    let mut st = d.src.lock();
                    while Instant::now() < until {
                        if d.src.stopped(&st) {
                            return Err(Error::Cancelled);
                        }
                        st = d.src.wait(st);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The handle the player keeps for stats, `interrupt` and `cancel`.
    pub fn handle(&self) -> &Arc<ProtocolSource> {
        &self.src
    }

    /// Whether a re-read's kept stream is still waiting to go to the player (another re-read
    /// now would lose it).
    pub fn has_kept(&self) -> bool {
        let st = self.src.lock();
        !st.kept.is_empty() || st.keep.is_some()
    }

    /// The bytes held in the kept stream.
    pub fn kept_bytes(&self) -> usize {
        self.src.lock().kept_bytes
    }

    /// Connects again when the connection is gone.
    fn connected(&mut self) -> Result<()> {
        if self.conn.is_some() && self.src.lock().dead.is_none() {
            return Ok(());
        }
        self.drop_conn("broken");
        self.connect()
    }

    /// Opens a connection and the file on it, and starts its reader thread.
    fn connect(&mut self) -> Result<()> {
        if self.src.stopped(&self.src.lock()) {
            return Err(Error::Cancelled);
        }
        let reconnect = self.opened;
        let addrs: Vec<_> = self.addr.to_socket_addrs()?.collect();
        let mut last = None;
        let mut sock = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, self.opts.connect_timeout) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let sock = match sock {
            Some(s) => s,
            None => {
                return Err(Error::Io(last.unwrap_or_else(|| {
                    std::io::Error::other(format!("{} has no address", self.addr))
                })))
            }
        };
        sock.set_nodelay(true)?;
        {
            // From here `cancel` can cut it off.
            let mut st = self.src.lock();
            if self.src.stopped(&st) {
                let _ = sock.shutdown(Shutdown::Both);
                return Err(Error::Cancelled);
            }
            st.sock = Some(sock.try_clone()?);
        }
        let opened = self.handshake(&sock);
        let (info, keyframes, features) = match opened {
            Ok(m) => m,
            Err(e) => {
                let _ = sock.shutdown(Shutdown::Both);
                if self.src.stopped(&self.src.lock()) {
                    return Err(Error::Cancelled);
                }
                return Err(e);
            }
        };
        if reconnect {
            // The same file, or the packets' track numbers would mean something else.
            if let Some(what) = changed(&self.manifest, &info) {
                let _ = sock.shutdown(Shutdown::Both);
                // Nothing is wrong with either: opened afresh, the film that is there plays.
                return Err(Error::Refused(format!(
                    "the file changed on the server ({what})"
                )));
            }
            // A server that came back without what the tracks were changed with would send
            // them as the player no longer expects them.
            let lost = self
                .transforms
                .iter()
                .any(|&(_, k)| !protocol::can_make(features, k));
            if lost {
                let _ = sock.shutdown(Shutdown::Both);
                return Err(Error::unsupported(
                    "the server can no longer convert this film's tracks",
                ));
            }
        } else {
            self.manifest = info.clone();
            self.info = info;
            self.keyframes = keyframes;
            self.opened = true;
        }
        // Per connection: a server restarted in between may be another version.
        self.features = features;
        sock.set_read_timeout(None)?;
        let reader = sock.try_clone()?;
        let epoch = {
            let mut st = self.src.lock();
            st.epoch += 1;
            st.dead = None;
            st.failed = None;
            st.last_word = None;
            st.seek_ok = None;
            st.eof = false;
            st.queue.clear();
            st.queued = 0;
            st.clear_kept();
            st.keep = None;
            st.last_in = Instant::now();
            st.server_waits = false;
            st.outage = None;
            st.wants_viewer = features & protocol::FEATURE_VIEWER_AT != 0;
            st.selected = self.selected.clone();
            if reconnect {
                st.stats.reconnects += 1;
            }
            st.epoch
        };
        {
            let mut out = self.src.out.lock().unwrap_or_else(|p| p.into_inner());
            out.epoch = epoch;
            out.sock = Some(sock);
        }
        let src = self.src.clone();
        let (keyframes, length) = (self.keyframes.clone(), self.info.duration);
        std::thread::Builder::new()
            .name("cp-core-stream".into())
            .spawn(move || read_loop(src, epoch, reader, keyframes, length))
            .map_err(Error::Io)?;
        self.conn = Some(epoch);
        self.started = false;
        if features & protocol::FEATURE_WAITS != 0 {
            self.send(&ClientMsg::TellWaits)?;
        }
        if features & protocol::FEATURE_WEIGHT != 0 && !reconnect {
            self.send(&ClientMsg::TellWeight)?;
        }
        Ok(())
    }

    /// Magic, OPEN (and the current selection) in one write; then the magic and MANIFEST back.
    fn handshake(&self, sock: &TcpStream) -> Result<(MediaInfo, Vec<Us>, u32)> {
        sock.set_read_timeout(Some(self.opts.read_timeout))?;
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(protocol::MAGIC);
        protocol::write_client(
            &mut out,
            &ClientMsg::Open {
                path: self.path.clone(),
                auth: self.auth.clone(),
                attempt: self.opts.attempt.clone().unwrap_or_default(),
            },
        )?;
        if let Some(t) = &self.selected {
            protocol::write_client(&mut out, &ClientMsg::Select { tracks: t.clone() })?;
        }
        // Before any seek, so no packet comes unchanged. (A first connection has none yet.)
        for &(track, kind) in &self.transforms {
            protocol::write_client(&mut out, &ClientMsg::Transform { track, kind })?;
        }
        let mut w = sock;
        w.write_all(&out)?;
        let mut r = sock;
        let mut magic = [0u8; 4];
        r.read_exact(&mut magic).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => {
                Error::Io(std::io::Error::other("the server closed the connection"))
            }
            _ => Error::Io(e),
        })?;
        if &magic != protocol::MAGIC {
            return Err(Error::Refused("not a core-stream server".into()));
        }
        let (msg, n) = protocol::read_server(&mut r).map_err(|e| match e {
            Error::Eof => Error::Io(std::io::Error::other("the server closed the connection")),
            e => e,
        })?;
        self.src.lock().count(n + 4);
        match msg {
            ServerMsg::Manifest {
                info,
                keyframes,
                features,
            } => Ok((info, keyframes, features)),
            ServerMsg::Error { code, message, .. } => Err(code.into_error(message)),
            _ => Err(Error::malformed("core-stream: expected a manifest")),
        }
    }

    fn send(&mut self, m: &ClientMsg) -> Result<()> {
        let Some(epoch) = self.conn else {
            return Err(Error::Io(std::io::Error::other("not connected")));
        };
        if let Err(e) = self.src.write(epoch, m) {
            self.drop_conn("write failed");
            let why = self.src.lock().last_word.take();
            return Err(why.map_or(e, |(code, m)| code.into_error(m)));
        }
        Ok(())
    }

    /// Lets go of a broken connection: the next seek makes a new one.
    fn drop_conn(&mut self, why: &str) {
        self.src.unplug();
        let mut st = self.src.lock();
        self.src.kill(&mut st, why);
        self.conn = None;
    }

    /// Asks for a new seek (or a scrub, or an exact seek) and waits for the server's answer.
    fn seek_to(&mut self, to: Us, how: SeekKind) -> Result<Us> {
        self.connected()?;
        self.gen += 1;
        let gen = self.gen;
        let (wake, started) = {
            let mut st = self.src.lock();
            let old = std::mem::replace(&mut st.gen, gen);
            let held = std::mem::take(&mut st.queue);
            let carried = std::mem::take(&mut st.kept);
            st.clear_kept();
            st.keep = None;
            if let SeekKind::Reread(only, _) = &how {
                // The stream so far goes on past where the server re-reads to: what is queued,
                // and what is still on its way of the old seek, is kept (but the new sound,
                // which comes again). So is what an earlier re-read still keeps: the server
                // won't send it again, and it comes before the queue.
                st.keep = Some((old, only.clone()));
                for p in carried.into_iter().chain(held) {
                    st.keep_packet(p);
                }
            }
            st.queued = 0;
            st.seek_ok = None;
            st.eof = false;
            st.failed = None;
            st.coming.stops();
            st.plain = matches!(how, SeekKind::Plain | SeekKind::Exact);
            self.src.cv.notify_all();
            (st.interrupts, Instant::now())
        };
        let scrub = how == SeekKind::Scrub;
        let msg = match how {
            SeekKind::Scrub => ClientMsg::Scrub { gen, to },
            SeekKind::Exact => ClientMsg::SeekExact { gen, to },
            SeekKind::Plain => ClientMsg::Seek { gen, to },
            SeekKind::Reread(only, after) => ClientMsg::Reread {
                gen,
                to,
                only,
                after,
            },
        };
        self.send(&msg)?;
        self.started = true;
        self.scrubbed = scrub;
        let mut st = self.src.lock();
        loop {
            if self.src.stopped(&st) || st.interrupts != wake {
                return Err(Error::Cancelled);
            }
            if let Some((kf, _)) = st.seek_ok {
                return Ok(kf);
            }
            if let Some((code, m)) = &st.failed {
                return Err(code.into_error(m.clone()));
            }
            if let Some(e) = st.lost(started, self.opts.read_timeout) {
                drop(st);
                self.drop_conn("the server went silent");
                return Err(e);
            }
            st = self.src.wait(st);
        }
    }

    /// The next queued packet of the current request, waiting for it.
    fn take(&mut self) -> Result<Packet> {
        let wake = self.src.lock().interrupts;
        let started = Instant::now();
        let mut st = self.src.lock();
        loop {
            if self.src.stopped(&st) || st.interrupts != wake {
                return Err(Error::Cancelled);
            }
            // After a re-read: the new sound up to where the kept stream ends comes first,
            // then the kept stream, then the rest.
            if !st.kept.is_empty() {
                let caught_up = match st.queue.front() {
                    Some(p) => p.pos > st.kept_upto,
                    None => st.eof || st.failed.is_some(),
                };
                if caught_up {
                    if let Some(p) = st.pop_kept() {
                        // Room in the budget: the reader may be waiting on it.
                        self.src.cv.notify_all();
                        return Ok(p);
                    }
                }
            }
            if let Some(p) = st.queue.pop_front() {
                st.queued -= p.data.len();
                self.src.cv.notify_all();
                return Ok(p);
            }
            if let Some((code, m)) = &st.failed {
                return Err(code.into_error(m.clone()));
            }
            if st.eof {
                return Err(Error::Eof);
            }
            if let Some(e) = st.lost(started, self.opts.read_timeout) {
                drop(st);
                self.drop_conn("the server went silent");
                return Err(e);
            }
            st = self.src.wait(st);
        }
    }
}

/// What tells the file a reconnect found from the one first opened, if anything: its length,
/// or a track's number, kind, codec or codec setup (both manifests as the server sent them,
/// before any change the player asked for).
fn changed(was: &MediaInfo, now: &MediaInfo) -> Option<String> {
    if was.duration != now.duration {
        return Some("its length".into());
    }
    if was.tracks.len() != now.tracks.len() {
        return Some("its tracks".into());
    }
    for (a, b) in was.tracks.iter().zip(&now.tracks) {
        let what = if a.id != b.id {
            "number"
        } else if a.kind != b.kind {
            "kind"
        } else if a.codec != b.codec {
            "codec"
        } else if a.private != b.private {
            "codec setup"
        } else {
            continue;
        };
        return Some(format!("track {}'s {what}", a.id));
    }
    None
}

impl Demuxer for ProtocolDemuxer {
    fn scrub_hints(&self) -> Option<shared::container::ScrubHints> {
        if self.features & protocol::FEATURE_SCRUB_HINT == 0 {
            return None;
        }
        let src = Arc::downgrade(&self.src);
        Some(Arc::new(move |to| {
            if let Some(src) = src.upgrade() {
                src.advise(&ClientMsg::ScrubHint { to });
            }
        }))
    }

    fn seek_cache_miss(&self) -> bool {
        self.src.lock().seek_ok.is_some_and(|(_, miss)| miss)
    }

    fn head_start_idle(&mut self, idle: bool) -> Result<()> {
        if self.features & protocol::FEATURE_HEAD_START_IDLE != 0 {
            self.send(&ClientMsg::HeadStartIdle(idle))?;
            if !idle {
                // Time spent on the title page is not a network throughput sample.
                let mut st = self.src.lock();
                st.rate_at = Instant::now();
                st.rate_bytes = 0;
                st.stats.rate = 0;
                st.coming.starts(Instant::now());
            }
        }
        Ok(())
    }

    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn read(&mut self) -> Result<Packet> {
        if self.scrubbed {
            // The server stopped after the scrub's one packet: nothing follows until a seek.
            return Err(Error::Eof);
        }
        if !self.started {
            // Read through from the first packet, as a file would.
            self.seek_to(Us::MIN, SeekKind::Plain)?;
        }
        self.take()
    }

    fn seek(&mut self, to: Us) -> Result<Us> {
        self.seek_to(to, SeekKind::Plain)
    }

    /// The server leaves out the pictures before `to` that nothing refers to, when it can.
    fn seek_exact(&mut self, to: Us) -> Result<(Us, Option<Us>)> {
        // Connected first: whether the server can is known per connection.
        self.connected()?;
        if self.features & protocol::FEATURE_SEEK_EXACT == 0 {
            return Ok((self.seek_to(to, SeekKind::Plain)?, None));
        }
        let kf = self.seek_to(to, SeekKind::Exact)?;
        Ok((kf, (to > kf).then_some(to)))
    }

    /// One message to the server, and back comes the keyframe alone: no sound, no other
    /// pictures, and nothing queued behind it to drain before the next one.
    fn scrub_frame(&mut self, to: Us, _video: TrackId) -> Result<(Us, Option<Packet>)> {
        let kf = self.seek_to(to, SeekKind::Scrub)?;
        // The packet is already on its way behind the answer (or EOF: no picture there).
        match self.take() {
            Ok(p) => Ok((kf, Some(p))),
            Err(Error::Eof) => Ok((kf, None)),
            Err(e) => Err(e),
        }
    }

    fn select(&mut self, tracks: &[TrackId]) {
        self.selected = Some(tracks.to_vec());
        {
            let mut st = self.src.lock();
            st.selected = self.selected.clone();
            st.coming.other_tracks();
        }
        self.src.keep_only(|p| tracks.contains(&p.track));
        if self.conn.is_some() {
            // A failed write marks the connection broken; the next seek reconnects.
            let _ = self.send(&ClientMsg::Select {
                tracks: tracks.to_vec(),
            });
        }
    }

    fn keyframes(&self) -> &[Us] {
        &self.keyframes
    }

    fn can_reread(&self) -> bool {
        self.features & protocol::FEATURE_REREAD != 0
    }

    /// The server sends `only` from `to` and everything selected past `after`; the queue's
    /// packets (not read yet, so past `after`) go: they come again.
    /// What an earlier re-read still keeps carries on into this one.
    fn reread(&mut self, to: Us, only: &[TrackId], after: u64) -> Result<Us> {
        self.connected()?;
        if !self.can_reread() {
            return Err(Error::unsupported(
                "the server can't re-read some tracks alone",
            ));
        }
        self.seek_to(to, SeekKind::Reread(only.to_vec(), after))
    }

    fn can_transform(&self, kind: Transform) -> bool {
        protocol::can_make(self.features, kind)
    }

    fn transform(&mut self, track: TrackId, kind: Transform) -> Result<()> {
        if !self.can_transform(kind) {
            return Err(Error::unsupported("the server can't transform tracks"));
        }
        if self.transforms.contains(&(track, kind)) {
            return Ok(());
        }
        let i = self
            .info
            .tracks
            .iter()
            .position(|t| t.id == track && kind.applies(t))
            .ok_or_else(|| Error::unsupported("no such track to transform"))?;
        if self.conn.is_some() {
            self.send(&ClientMsg::Transform { track, kind })?;
        }
        kind.apply_to(&mut self.info.tracks[i]);
        self.transforms.push((track, kind));
        // Packets already queued came unchanged: the next seek starts afresh. Before one, the
        // server has sent nothing of the track yet.
        self.src.keep_only(|p| p.track != track);
        Ok(())
    }
}

impl Drop for ProtocolDemuxer {
    fn drop(&mut self) {
        if self.conn.is_some() {
            let _ = self.send(&ClientMsg::Close);
        }
        self.src.unplug();
        let mut st = self.src.lock();
        if let Some(s) = st.sock.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        st.epoch += 1;
        st.queue.clear();
        st.queued = 0;
        st.clear_kept();
        self.src.cv.notify_all();
    }
}

/// Takes frames off one connection until it breaks or a newer one replaces it, and
/// acknowledges them as they come.
fn read_loop(
    src: Arc<ProtocolSource>,
    epoch: u64,
    sock: TcpStream,
    keyframes: Vec<Us>,
    length: Option<Us>,
) {
    let mut r = BufReader::with_capacity(READ_BUFFER, sock);
    let (mut received, mut acked) = (0u64, 0u64);
    loop {
        let got = protocol::read_server(&mut r);
        if let Ok((_, n)) = &got {
            received += *n as u64;
            // Before the packet is queued (which may wait): the server's window is about
            // the network, and these bytes are off it. A failed write shows as a failed read.
            if received - acked >= protocol::ACK_EVERY
                && src.write(epoch, &ClientMsg::Ack { received }).is_ok()
            {
                acked = received;
            }
        }
        let mut st = src.lock();
        if st.epoch != epoch {
            return;
        }
        let (msg, n) = match got {
            Ok(m) => m,
            Err(e) => {
                st.dead = Some(match e {
                    Error::Eof => "the server closed the connection".into(),
                    e => e.to_string(),
                });
                src.cv.notify_all();
                return;
            }
        };
        st.count(n);
        st.last_word = match &msg {
            ServerMsg::Error {
                gen: 0,
                code,
                message,
            } => Some((*code, message.clone())),
            _ => None,
        };
        let mut waits_since = None;
        if let ServerMsg::Outage { saved } = msg {
            st.outage = saved;
            continue;
        }
        if let ServerMsg::Weight { bytes } = msg {
            st.coming.weighs(&keyframes, &bytes, length);
            continue;
        }
        st.server_waits = matches!(msg, ServerMsg::Waiting);
        match msg {
            ServerMsg::Packet { gen, packet } => loop {
                if st.epoch != epoch || src.stopped(&st) {
                    return;
                }
                if st.keep.as_ref().is_some_and(|k| k.0 == gen) {
                    st.keep_packet(packet);
                    src.cv.notify_all();
                    break; // the stream a REREAD carries on
                }
                if gen != st.gen || !st.wants(packet.track) {
                    break; // from before a seek, or a track no longer wanted
                }
                // The kept stream shares the budget (a re-read's sound still comes one packet
                // at a time, so it always gets through to free it).
                if st.queue.is_empty()
                    || (st.queued + st.kept_bytes + packet.data.len() <= src.queue_bytes
                        && st.queue.len() < QUEUE_PACKETS)
                {
                    if st.plain {
                        st.coming.packet(packet.pos, packet.data.len());
                    }
                    st.queued += packet.data.len();
                    st.queue.push_back(packet);
                    src.cv.notify_all();
                    break;
                }
                let waits_since = *waits_since.get_or_insert_with(Instant::now);
                st = src.wait(st);
                st.coming.waited(waits_since, Instant::now());
            },
            ServerMsg::SeekOk {
                gen,
                keyframe,
                cache_miss,
            } if gen == st.gen => {
                st.seek_ok = Some((keyframe, cache_miss));
                if st.plain {
                    st.coming.starts(Instant::now());
                }
                // The server has moved to `gen`: no packets of the old generation follow.
                st.keep = None;
                src.cv.notify_all();
            }
            ServerMsg::Eof { gen } if gen == st.gen => {
                st.eof = true;
                st.coming.stops();
                src.cv.notify_all();
            }
            ServerMsg::Error { gen, code, message } if gen == st.gen || gen == 0 => {
                st.failed = Some((code, message));
                st.keep = None;
                src.cv.notify_all();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::codec::Transform;
    use shared::media::{AudioParams, Codec, Kind, Track};

    fn film() -> MediaInfo {
        let t = |id, kind, codec, private: &[u8]| Track {
            id,
            kind,
            codec,
            codec_id: String::new(),
            private: private.into(),
            language: String::new(),
            name: String::new(),
            default: false,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: (kind == Kind::Audio).then_some(AudioParams {
                sample_rate: 48_000,
                channels: 6,
                bits: 0,
            }),
        };
        MediaInfo {
            duration: Some(Us::from_secs(20)),
            tracks: vec![
                t(0, Kind::Video, Codec::H264, &[1, 2, 3]),
                t(1, Kind::Audio, Codec::TrueHd, &[]),
                t(2, Kind::Subtitle, Codec::Srt, &[]),
            ],
            ..MediaInfo::default()
        }
    }

    /// The server says the film is gone and hangs up, just as the player asks for a place.
    #[test]
    fn a_seek_does_not_hide_why_the_server_hung_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("core://{}/film", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut magic = [0; 4];
            sock.read_exact(&mut magic).unwrap();
            protocol::read_client(&mut sock).unwrap();
            sock.write_all(protocol::MAGIC).unwrap();
            let manifest = ServerMsg::Manifest {
                info: film(),
                keyframes: Vec::new(),
                features: 0,
            };
            protocol::write_server(&mut sock, &manifest).unwrap();
            let gone = ServerMsg::Error {
                gen: 0,
                code: ErrCode::from_error(&Error::Refused(String::new())),
                message: "no such file".into(),
            };
            protocol::write_server(&mut sock, &gone).unwrap();
            // The seek comes after that was said, and gets no answer.
            protocol::read_client(&mut sock).unwrap();
        });
        let mut film = ProtocolDemuxer::open(&url, HttpOptions::default()).unwrap();
        while film.src.lock().failed.is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let e = film.seek(Us(0)).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        assert!(e.to_string().contains("no such file"), "{e}");
        server.join().unwrap();
    }

    #[test]
    fn the_same_file_passes() {
        assert_eq!(changed(&film(), &film()), None);
    }

    #[test]
    fn a_swapped_file_with_the_same_length_and_track_count_is_caught() {
        let was = film();
        // The sound and subtitle tracks swapped places.
        let mut now = film();
        now.tracks.swap(1, 2);
        assert!(changed(&was, &now).is_some());
        let mut now = film();
        now.tracks[1].kind = Kind::Subtitle;
        assert_eq!(changed(&was, &now).as_deref(), Some("track 1's kind"));
        // Another encode: same tracks, other codecs or setup.
        let mut now = film();
        now.tracks[1].codec = Codec::Ac3;
        assert_eq!(changed(&was, &now).as_deref(), Some("track 1's codec"));
        let mut now = film();
        now.tracks[0].private = vec![1, 2, 4].into();
        assert_eq!(
            changed(&was, &now).as_deref(),
            Some("track 0's codec setup")
        );
        let mut now = film();
        now.tracks[2].id = 3;
        assert_eq!(changed(&was, &now).as_deref(), Some("track 2's number"));
        let mut now = film();
        now.duration = Some(Us::from_secs(21));
        assert_eq!(changed(&was, &now).as_deref(), Some("its length"));
    }

    #[test]
    fn tracks_the_player_changed_are_compared_as_the_server_sent_them() {
        // The player's own view after asking for PCM differs from the server's manifest;
        // the check is against the manifest kept as it came.
        let manifest = film();
        let mut local = film();
        Transform::AudioPcm.apply_to(&mut local.tracks[1]);
        assert!(changed(&local, &film()).is_some());
        assert_eq!(changed(&manifest, &film()), None);
    }

    #[test]
    fn kept_stream_tracks_bytes_and_drops_reread_tracks() {
        let src = ProtocolSource::new(None, 256 << 10);
        let pkt = |track: TrackId, pos: u64, len: usize| Packet {
            track,
            pts: Us::ZERO,
            dts: None,
            duration: None,
            key: false,
            data: vec![0; len],
            pos,
        };
        let mut st = src.lock();
        st.selected = Some(vec![0, 2]);
        st.keep = Some((1, vec![2]));
        // Track 0 (video, selected, not re-read) is kept; track 2 (re-read) and track 1
        // (no longer selected) are dropped.
        st.keep_packet(pkt(0, 100, 1_000));
        st.keep_packet(pkt(2, 150, 500));
        st.keep_packet(pkt(1, 180, 500));
        st.keep_packet(pkt(0, 250, 2_500));
        assert_eq!(st.kept.len(), 2);
        assert_eq!(st.kept_bytes, 3_500);
        assert_eq!(st.kept_upto, 250);

        assert_eq!(st.pop_kept().unwrap().pos, 100);
        assert_eq!(st.kept_bytes, 2_500);
        st.clear_kept();
        assert!(st.kept.is_empty());
        assert_eq!(st.kept_bytes, 0);
        assert_eq!(st.kept_upto, 0);
    }
}
