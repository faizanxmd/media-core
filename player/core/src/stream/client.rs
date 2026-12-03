//! The player's side of `core-stream`: a `Demuxer` whose packets come from the server.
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

use super::proto::{self, ClientMsg, ErrCode, ServerMsg};
use crate::codec::Transform;
use crate::container::Demuxer;
use crate::error::{Error, Result};
use crate::io::{ByteSource, Halt, HttpOptions, SourceStats};
use crate::media::{MediaInfo, Packet, TrackId};
use crate::time::Us;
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum SeekKind {
    Plain,
    Scrub,
    /// The pictures before the target nothing refers to may be left out.
    Exact,
}

/// The connection's state, shared by the demuxer, its reader thread and the engine (which
/// holds it as the film's `ByteSource`, for stats, `interrupt` and `cancel`).
pub struct CoreStreamSource {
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
    /// The seek generation wanted: packets of any other are dropped.
    gen: u64,
    /// The tracks wanted, when selected.
    selected: Option<Vec<TrackId>>,
    /// The server's answer to the current seek.
    seek_ok: Option<Us>,
    /// The current seek's stream has ended.
    eof: bool,
    /// The server reported this since the current seek.
    failed: Option<(ErrCode, String)>,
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

impl CoreStreamSource {
    fn new(halt: Option<Arc<Halt>>, queue_bytes: usize) -> CoreStreamSource {
        let now = Instant::now();
        CoreStreamSource {
            out: Mutex::new(Out::default()),
            s: Mutex::new(State {
                queue: VecDeque::new(),
                queued: 0,
                gen: 0,
                selected: None,
                seek_ok: None,
                eof: false,
                failed: None,
                epoch: 0,
                dead: None,
                sock: None,
                cancelled: false,
                interrupts: 0,
                last_in: now,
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
        proto::write_client(&mut buf, m)?;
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
        self.rate_bytes += n as u64;
        let span = now.duration_since(self.rate_at);
        if span >= Duration::from_millis(500) {
            self.stats.rate = (self.rate_bytes as f64 / span.as_secs_f64()) as u64;
            self.rate_at = now;
            self.rate_bytes = 0;
        }
    }

    fn wants(&self, track: TrackId) -> bool {
        self.selected.as_ref().is_none_or(|s| s.contains(&track))
    }
}

impl ByteSource for CoreStreamSource {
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
        s.cached = st.queued as u64;
        s
    }
}

/// Packets of one file on a streaming server.
pub struct CoreStreamDemuxer {
    src: Arc<CoreStreamSource>,
    addr: String,
    path: String,
    auth: String,
    opts: HttpOptions,
    info: MediaInfo,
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
    /// The current connection's server's `proto::FEATURE_*` bits.
    features: u32,
    /// Tracks the server changes as it sends them; asked for again on every connection.
    transforms: Vec<(TrackId, Transform)>,
}

impl CoreStreamDemuxer {
    /// Connects, opens the file and reads its manifest. A server that can't be reached is
    /// tried again for a few seconds; one that refuses fails at once.
    pub fn open(uri: &str, opts: HttpOptions) -> Result<CoreStreamDemuxer> {
        let (addr, path) = super::parse_uri(uri)?;
        let auth = opts
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let src = Arc::new(CoreStreamSource::new(opts.halt.clone(), opts.read_ahead));
        if let Some(h) = &opts.halt {
            let s: Arc<dyn ByteSource> = src.clone();
            h.watch_source(Arc::downgrade(&s));
        }
        let mut d = CoreStreamDemuxer {
            src,
            addr,
            path,
            auth,
            opts,
            info: MediaInfo::default(),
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

    /// The handle the engine keeps for stats, `interrupt` and `cancel`.
    pub fn handle(&self) -> &Arc<CoreStreamSource> {
        &self.src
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
            if info.tracks.len() != self.info.tracks.len() || info.duration != self.info.duration {
                let _ = sock.shutdown(Shutdown::Both);
                return Err(Error::malformed("the file changed on the server"));
            }
            // A server that came back without what the tracks were changed with would send
            // them as the player no longer expects them.
            let lost = self
                .transforms
                .iter()
                .any(|&(_, k)| features & proto::feature_of(k) == 0);
            if lost {
                let _ = sock.shutdown(Shutdown::Both);
                return Err(Error::unsupported(
                    "the server can no longer convert this film's tracks",
                ));
            }
        } else {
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
            st.seek_ok = None;
            st.eof = false;
            st.queue.clear();
            st.queued = 0;
            st.last_in = Instant::now();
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
        std::thread::Builder::new()
            .name("cp-core-stream".into())
            .spawn(move || read_loop(src, epoch, reader))
            .map_err(Error::Io)?;
        self.conn = Some(epoch);
        self.started = false;
        Ok(())
    }

    /// Magic, OPEN (and the current selection) in one write; then the magic and MANIFEST back.
    fn handshake(&self, sock: &TcpStream) -> Result<(MediaInfo, Vec<Us>, u32)> {
        sock.set_read_timeout(Some(self.opts.read_timeout))?;
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(proto::MAGIC);
        proto::write_client(
            &mut out,
            &ClientMsg::Open {
                path: self.path.clone(),
                auth: self.auth.clone(),
            },
        )?;
        if let Some(t) = &self.selected {
            proto::write_client(&mut out, &ClientMsg::Select { tracks: t.clone() })?;
        }
        // Before any seek, so no packet comes unchanged. (A first connection has none yet.)
        for &(track, kind) in &self.transforms {
            proto::write_client(&mut out, &ClientMsg::Transform { track, kind })?;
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
        if &magic != proto::MAGIC {
            return Err(Error::Refused("not a core-stream server".into()));
        }
        let (msg, n) = proto::read_server(&mut r).map_err(|e| match e {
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
            return Err(e);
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
        let broken = self.src.lock().dead.is_some();
        if broken || self.conn.is_none() {
            self.drop_conn("broken");
            self.connect()?;
        }
        self.gen += 1;
        let gen = self.gen;
        let (wake, started) = {
            let mut st = self.src.lock();
            st.gen = gen;
            st.queue.clear();
            st.queued = 0;
            st.seek_ok = None;
            st.eof = false;
            st.failed = None;
            self.src.cv.notify_all();
            (st.interrupts, Instant::now())
        };
        let msg = match how {
            SeekKind::Scrub => ClientMsg::Scrub { gen, to },
            SeekKind::Exact => ClientMsg::SeekExact { gen, to },
            SeekKind::Plain => ClientMsg::Seek { gen, to },
        };
        self.send(&msg)?;
        self.started = true;
        self.scrubbed = how == SeekKind::Scrub;
        let mut st = self.src.lock();
        loop {
            if self.src.stopped(&st) || st.interrupts != wake {
                return Err(Error::Cancelled);
            }
            if let Some(kf) = st.seek_ok {
                return Ok(kf);
            }
            if let Some((code, m)) = &st.failed {
                return Err(code.into_error(m.clone()));
            }
            if let Some(why) = &st.dead {
                let e = Error::Io(std::io::Error::other(format!("core-stream: {why}")));
                drop(st);
                self.drop_conn("broken");
                return Err(e);
            }
            if started.max(st.last_in).elapsed() > self.opts.read_timeout {
                drop(st);
                self.drop_conn("the server went silent");
                return Err(Error::Io(std::io::ErrorKind::TimedOut.into()));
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
            if let Some(why) = &st.dead {
                let e = Error::Io(std::io::Error::other(format!("core-stream: {why}")));
                drop(st);
                self.drop_conn("broken");
                return Err(e);
            }
            if started.max(st.last_in).elapsed() > self.opts.read_timeout {
                drop(st);
                self.drop_conn("the server went silent");
                return Err(Error::Io(std::io::ErrorKind::TimedOut.into()));
            }
            st = self.src.wait(st);
        }
    }
}

impl Demuxer for CoreStreamDemuxer {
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
        if self.conn.is_none() || self.src.lock().dead.is_some() {
            self.drop_conn("broken");
            self.connect()?;
        }
        if self.features & proto::FEATURE_SEEK_EXACT == 0 {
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
            let before = st.queue.len();
            st.queue.retain(|p| tracks.contains(&p.track));
            if st.queue.len() != before {
                st.queued = st.queue.iter().map(|p| p.data.len()).sum();
                self.src.cv.notify_all();
            }
        }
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

    fn can_transform(&self, kind: Transform) -> bool {
        self.features & proto::feature_of(kind) != 0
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
        let mut st = self.src.lock();
        let before = st.queue.len();
        st.queue.retain(|p| p.track != track);
        if st.queue.len() != before {
            st.queued = st.queue.iter().map(|p| p.data.len()).sum();
            self.src.cv.notify_all();
        }
        Ok(())
    }
}

impl Drop for CoreStreamDemuxer {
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
        self.src.cv.notify_all();
    }
}

/// Takes frames off one connection until it breaks or a newer one replaces it, and
/// acknowledges them as they come.
fn read_loop(src: Arc<CoreStreamSource>, epoch: u64, sock: TcpStream) {
    let mut r = BufReader::with_capacity(READ_BUFFER, sock);
    let (mut received, mut acked) = (0u64, 0u64);
    loop {
        let got = proto::read_server(&mut r);
        if let Ok((_, n)) = &got {
            received += *n as u64;
            // Before the packet is queued (which may wait): the server's window is about
            // the network, and these bytes are off it. A failed write shows as a failed read.
            if received - acked >= proto::ACK_EVERY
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
        match msg {
            ServerMsg::Packet { gen, packet } => loop {
                if st.epoch != epoch || src.stopped(&st) {
                    return;
                }
                if gen != st.gen || !st.wants(packet.track) {
                    break; // from before a seek, or a track no longer wanted
                }
                if st.queue.is_empty()
                    || (st.queued + packet.data.len() <= src.queue_bytes
                        && st.queue.len() < QUEUE_PACKETS)
                {
                    st.queued += packet.data.len();
                    st.queue.push_back(packet);
                    src.cv.notify_all();
                    break;
                }
                st = src.wait(st);
            },
            ServerMsg::SeekOk { gen, keyframe } if gen == st.gen => {
                st.seek_ok = Some(keyframe);
                src.cv.notify_all();
            }
            ServerMsg::Eof { gen } if gen == st.gen => {
                st.eof = true;
                src.cv.notify_all();
            }
            ServerMsg::Error { gen, code, message } if gen == st.gen || gen == 0 => {
                st.failed = Some((code, message));
                src.cv.notify_all();
            }
            _ => {}
        }
    }
}
