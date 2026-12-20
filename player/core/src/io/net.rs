//! A file on the engine, read over HTTP.
//!
//! One background "pump" keeps a single long response open and pours it into the block cache,
//! staying `read_ahead` bytes ahead of the reader. That is the fastest way to move a film over a
//! LAN: one TCP stream, no request per chunk. Reads that land far from the pump (an MKV's index
//! at the end of the file) are fetched directly as one short range, without moving the pump.
//! A seek moves the pump (`will_read`). When the network drops, the pump reconnects where it was
//! with a short backoff; readers simply wait, so a blip never reaches the screen.
//!
//! After the pump moves, it starts with a small read-ahead that grows by what the reader
//! actually reads, up to `read_ahead`: a scrub that wants one picture fetches little more than
//! that picture, and playing that goes on gets the full read-ahead within seconds. Linux
//! treats a local file's read-ahead the same way.
//!
//! A link that stops working for good (403, 404, 410: a signed CDN link that expired) is asked
//! for again through `HttpOptions::renew`, when there is one, and reading carries on.

use super::cache::BlockCache;
use super::http::{abort, Reply, Request, Response, Url};
use super::{ByteSource, SourceStats};
use crate::error::{Error, Result};
use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Weak;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// How long a server that fails outright (busy, restarting, unreachable) is tried again
/// before the error counts: long enough for the engine to restart under a viewer.
const RETRY_FOR: Duration = Duration::from_secs(8);
/// The pump counts what it reads in steps this big (a block can take seconds on a slow link).
const PROGRESS_STEP: usize = 16 << 10;
/// Longest the pump's socket may stay silent before it reconnects (see `pump_timeout`).
const PUMP_SILENCE: Duration = Duration::from_secs(7);

/// Backoff for one request that keeps failing.
struct Retry {
    /// When the first attempt began: the time attempts take counts too.
    since: Instant,
    n: u32,
}

impl Retry {
    fn start() -> Retry {
        Retry {
            since: Instant::now(),
            n: 0,
        }
    }

    /// After a failed attempt: how long to wait before the next one, or None to give up.
    fn after(&mut self, e: &Error) -> Option<Duration> {
        if !e.is_transient() || self.since.elapsed() >= RETRY_FOR {
            return None;
        }
        self.n += 1;
        Some(Duration::from_millis((100u64 << self.n.min(4)).min(1600)))
    }
}

/// Gets a fresh link to the same file when the one in use is refused (it expired).
#[derive(Clone)]
pub struct Renew(pub Arc<dyn Fn() -> Result<String> + Send + Sync>);

impl std::fmt::Debug for Renew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Renew")
    }
}

/// A link is asked for again at most this often: a file that is really gone fails soon.
const RENEW_EVERY: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct HttpOptions {
    /// Sent with every request (the device key: `Authorization: Bearer …`).
    pub headers: Vec<(String, String)>,
    /// Bytes kept in memory: read-ahead plus what was read recently (the back buffer).
    pub cache: usize,
    /// How far ahead of the reader the pump runs.
    pub read_ahead: usize,
    pub block: usize,
    pub connect_timeout: Duration,
    /// How long a read waits with no data arriving before failing with a (transient) error.
    /// A slow server that keeps sending is waited for.
    pub read_timeout: Duration,
    /// Stops every source opened with these options at once (the player closing).
    pub halt: Option<Arc<Halt>>,
    /// Asked for a new link when the server refuses the one in use.
    pub renew: Option<Renew>,
    /// Playback attempt id for explicit `core://` connection correlation (prewarm, play, reconnect).
    pub attempt: Option<String>,
}

impl Default for HttpOptions {
    fn default() -> Self {
        HttpOptions {
            headers: Vec::new(),
            cache: 64 << 20,
            read_ahead: 24 << 20,
            block: 256 << 10,
            connect_timeout: Duration::from_secs(4),
            read_timeout: Duration::from_secs(20),
            halt: None,
            renew: None,
            attempt: None,
        }
    }
}

/// Stops network work from another thread: once halted, requests under way are cut off, the
/// sources are cancelled, and opening gives up.
#[derive(Debug, Default)]
pub struct Halt {
    set: AtomicBool,
    held: Mutex<Held>,
}

#[derive(Debug, Default)]
struct Held {
    sources: Vec<Weak<Inner>>,
    /// Other sources (a `core://` connection) cancelled the same way.
    others: Vec<Weak<dyn ByteSource>>,
    /// Sockets of sources still opening.
    opening: HashMap<u64, TcpStream>,
    next: u64,
}

impl Halt {
    pub fn halt(&self) {
        self.set.store(true, Ordering::Release);
        let sources: (Vec<Arc<Inner>>, Vec<Arc<dyn ByteSource>>) = {
            let mut h = self.held();
            for sock in h.opening.values() {
                abort(sock);
            }
            let others: Vec<_> = h.others.drain(..).filter_map(|w| w.upgrade()).collect();
            (
                h.sources.drain(..).filter_map(|w| w.upgrade()).collect(),
                others,
            )
        };
        // Outside our lock: a source takes its own.
        for s in sources.0 {
            s.cancel();
        }
        for s in sources.1 {
            s.cancel();
        }
    }

    /// Cancels `source` with the rest when halted (and at once, if it already is).
    pub fn watch_source(&self, source: Weak<dyn ByteSource>) {
        {
            let mut h = self.held();
            h.others.retain(|w| w.strong_count() > 0);
            h.others.push(source.clone());
        }
        if self.is_set() {
            if let Some(s) = source.upgrade() {
                s.cancel();
            }
        }
    }

    pub fn is_set(&self) -> bool {
        self.set.load(Ordering::Acquire)
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Keeps the socket of an opening request to cut off; aborted at once if already halted.
    fn watch_opening(&self, sock: &TcpStream) -> u64 {
        let mut h = self.held();
        h.next += 1;
        let id = h.next;
        if let Ok(c) = sock.try_clone() {
            h.opening.insert(id, c);
        }
        if self.is_set() {
            abort(sock);
        }
        id
    }

    fn unwatch_opening(&self, id: u64) {
        self.held().opening.remove(&id);
    }

    /// Cancels `inner` with the rest when halted (and at once, if it already is).
    fn watch(&self, inner: &Arc<Inner>) {
        {
            let mut h = self.held();
            h.sources.retain(|w| w.strong_count() > 0);
            h.sources.push(Arc::downgrade(inner));
        }
        if self.is_set() {
            inner.cancel();
        }
    }
}

pub struct HttpSource {
    inner: Arc<Inner>,
}

struct Inner {
    opts: HttpOptions,
    len: u64,
    state: Mutex<State>,
    /// Signalled when a block lands, the pump fails, or the source is cancelled.
    data: Condvar,
    /// Signalled when the reader moves (the pump may run again) or the pump is redirected.
    wake: Condvar,
}

struct State {
    /// Where the file is (a renewed link replaces it).
    url: Url,
    /// When the link was last asked for again.
    renewed_at: Option<Instant>,
    cache: BlockCache,
    /// Where the pump writes next.
    pump_at: u64,
    /// Bumped to redirect the pump (to the `pump_at` set with it).
    gen: u64,
    /// Socket of the response being pumped, to abort it on redirect or cancel.
    pump_sock: Option<TcpStream>,
    /// The start of the block the pump was filling when its connection dropped, and the bytes
    /// it had: the next connection resumes mid-block instead of fetching them again.
    partial: Option<(u64, Vec<u8>)>,
    /// The furthest point the reader has asked for.
    read_pos: u64,
    /// Where the pump last moved to: the read-ahead grows with what is read past it.
    run_from: u64,
    /// Last block fetched directly; a read of the next one means a new sequential run.
    last_direct: Option<u64>,
    /// Sockets of direct fetches under way, to abort them on interrupt or cancel.
    direct: HashMap<u64, TcpStream>,
    next_direct: u64,
    cancelled: bool,
    error: Option<String>,
    /// The server refused for good: every read fails at once with this, no more retries.
    refused: Option<String>,
    /// Bumped by `interrupt`: a read that began before gives up.
    interrupts: u64,
    stats: SourceStats,
    rate_at: Instant,
    rate_bytes: u64,
    /// The link's last measured speed (bytes a second; 0 until known). Unlike `stats.rate` it
    /// stays while the pump idles: it says how soon the pump reaches a place.
    speed: u64,
}

impl HttpSource {
    pub fn open(url: &str, mut opts: HttpOptions) -> Result<HttpSource> {
        let asked = Url::parse(url)?;
        let mut url = asked.clone();
        // The first response tells the size and proves ranges work; the pump keeps reading it.
        // Redirects are followed here, once: every later request goes straight to the end.
        // A busy, restarting or briefly unreachable server is tried again for a while; a
        // refusal (404, 403) fails at once.
        let mut hops = 0;
        let mut retry = Retry::start();
        let halted = || opts.halt.as_ref().is_some_and(|h| h.is_set());
        let first = loop {
            if halted() {
                return Err(Error::Cancelled);
            }
            // Credentials go only to the server they were given for.
            let headers: Vec<(String, String)> = if url.same_server(&asked) {
                opts.headers.clone()
            } else {
                private_dropped(&opts.headers)
            };
            let mut watched = None;
            let r = Request {
                url: &url,
                headers: &headers,
                from: 0,
                to: None,
                connect_timeout: opts.connect_timeout,
                read_timeout: opts.read_timeout,
            }
            .exchange(|sock| {
                // A second socket for the same attempt (an idle one that had closed) replaces
                // the first.
                if let (Some(h), Some(id)) = (&opts.halt, watched.take()) {
                    h.unwatch_opening(id);
                }
                watched = opts.halt.as_ref().map(|h| h.watch_opening(sock));
            });
            if let (Some(h), Some(id)) = (&opts.halt, watched) {
                h.unwatch_opening(id);
            }
            let r = match r {
                Ok(r) => r,
                Err(e) => match retry.after(&e) {
                    Some(wait) => {
                        let until = Instant::now() + wait;
                        while Instant::now() < until && !halted() {
                            thread::sleep(Duration::from_millis(50).min(wait));
                        }
                        continue;
                    }
                    None => return Err(e),
                },
            };
            match r {
                Reply::Body(b) => break b,
                Reply::Moved(to) if hops < 5 => {
                    url = url.join(&to)?;
                    hops += 1;
                }
                Reply::Moved(_) => return Err(Error::Http("too many redirects".into())),
            }
        };
        if !url.same_server(&asked) {
            opts.headers = private_dropped(&opts.headers);
        }
        let len = first
            .total
            .ok_or_else(|| Error::Http("server did not say the file size".into()))?;
        if !first.ranges {
            // It could only ever play from the start, with no seeking: not a server for films.
            return Err(Error::unsupported("the server can't send part of a file"));
        }
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                url,
                renewed_at: None,
                cache: BlockCache::new(opts.block, opts.cache),
                pump_at: 0,
                gen: 0,
                pump_sock: first.aborter().ok(),
                partial: None,
                read_pos: 0,
                run_from: 0,
                last_direct: None,
                direct: HashMap::new(),
                next_direct: 0,
                cancelled: false,
                error: None,
                refused: None,
                interrupts: 0,
                stats: SourceStats::default(),
                rate_at: Instant::now(),
                rate_bytes: 0,
                speed: 0,
            }),
            opts,
            len,
            data: Condvar::new(),
            wake: Condvar::new(),
        });
        if let Some(h) = &inner.opts.halt {
            h.watch(&inner);
        }
        let pump = inner.clone();
        thread::Builder::new()
            .name("cp-http".into())
            .spawn(move || pump.pump(Some(first)))
            .map_err(Error::Io)?;
        Ok(HttpSource { inner })
    }
}

impl Drop for HttpSource {
    fn drop(&mut self) {
        self.inner.cancel();
    }
}

impl ByteSource for HttpSource {
    fn len(&self) -> Option<u64> {
        Some(self.inner.len)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn will_read(&self, offset: u64) {
        let mut s = self.inner.lock();
        self.inner.redirect(&mut s, offset);
    }
    fn cancel(&self) {
        self.inner.cancel();
    }
    fn interrupt(&self) {
        let mut s = self.inner.lock();
        s.interrupts += 1;
        for sock in s.direct.values() {
            abort(sock);
        }
        self.inner.data.notify_all();
    }
    fn stats(&self) -> SourceStats {
        let s = self.inner.lock();
        SourceStats {
            cached: s.cache.used() as u64,
            ..s.stats
        }
    }
}

/// The headers without credentials, for another server than the one they were given for.
fn private_dropped(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("cookie")
        })
        .cloned()
        .collect()
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn block(&self) -> u64 {
        self.opts.block as u64
    }

    fn cancel(&self) {
        let mut s = self.lock();
        s.cancelled = true;
        if let Some(sock) = s.pump_sock.take() {
            abort(&sock);
        }
        for sock in s.direct.values() {
            abort(sock);
        }
        self.data.notify_all();
        self.wake.notify_all();
    }

    /// How far the pump may run ahead of the reader now: a little after it moved, more the
    /// further the reader has read on since.
    fn ahead(&self, s: &State) -> u64 {
        let most = self.opts.read_ahead as u64;
        let start = (self.block() * 4).min(most);
        (start + s.read_pos.saturating_sub(s.run_from)).min(most)
    }

    /// How far past the pump a read may be and still be worth waiting for: what the link
    /// brings in `secs` (at least two blocks), within `most`; `most` while the speed is
    /// still unknown.
    fn near(&self, s: &State, secs: f64, most: u64) -> u64 {
        if s.speed == 0 {
            return most;
        }
        let by_speed = (s.speed as f64 * secs) as u64;
        by_speed.clamp(self.block() * 2, most.max(self.block() * 2))
    }

    /// Will the pump bring `offset` soon, where it is? Its current block (perhaps half
    /// filled) and up to `near` bytes past it; never a block it has already passed (that may
    /// have been dropped from the cache) nor anything once it has reached the end.
    fn pump_reaches(&self, s: &State, offset: u64, near: u64) -> bool {
        let bs = self.block();
        s.pump_at < self.len && offset / bs >= s.pump_at / bs && offset < s.pump_at + near
    }

    /// Points the pump at the first byte from `offset` on that isn't cached (within the
    /// read-ahead), unless it is already there or about to be.
    fn redirect(&self, s: &mut State, offset: u64) {
        let bs = self.block();
        s.read_pos = offset;
        let idx = offset / bs;
        let end = self.len.div_ceil(bs);
        let span = (self.opts.read_ahead as u64 / bs).max(1);
        let mut first = idx;
        while first < end && first - idx < span && s.cache.has(first) {
            first += 1;
        }
        let most = (self.opts.read_ahead as u64 / 4).max(bs * 4);
        let near = self.near(s, 0.5, most);
        let at = (first * bs).min(self.len);
        if at == s.pump_at || self.pump_reaches(s, at, near) {
            self.wake.notify_all();
            return;
        }
        s.gen += 1;
        // Moved at once, not when the pump wakes: a read that follows straight away must see
        // the pump coming, or it fetches the block itself as well.
        s.pump_at = at;
        s.run_from = offset;
        s.partial = None;
        if let Some(sock) = s.pump_sock.take() {
            abort(&sock);
        }
        self.wake.notify_all();
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = (self.len - offset).min(buf.len() as u64) as usize;
        let buf = &mut buf[..want];
        let mut deadline = Instant::now() + self.opts.read_timeout;
        let mut s = self.lock();
        let interrupts = s.interrupts;
        let mut seen = s.stats.bytes_in;
        loop {
            if s.cancelled || s.interrupts != interrupts {
                return Err(Error::Cancelled);
            }
            let n = s.cache.read(offset, buf);
            if n > 0 {
                // A cached block far ahead (an index read near the end) is no sign of where
                // playing is: moving the reader there would let the pump run off unthrottled.
                let in_run = offset <= s.read_pos + self.opts.read_ahead as u64;
                if in_run && offset + n as u64 > s.read_pos {
                    s.read_pos = offset + n as u64;
                    self.wake.notify_all();
                }
                return Ok(n);
            }
            // What's cached still plays; nothing more will come.
            if let Some(m) = &s.refused {
                return Err(Error::Refused(m.clone()));
            }
            let idx = offset / self.block();
            let most = (self.opts.read_ahead as u64 / 2).max(self.block() * 8);
            let near = self.near(&s, 1.0, most);
            let pump_will_get_it = self.pump_reaches(&s, offset, near);
            if pump_will_get_it {
                if offset > s.read_pos {
                    s.read_pos = offset;
                }
                self.wake.notify_all();
                let now = Instant::now();
                if s.stats.bytes_in != seen {
                    // Bytes are arriving: the server is slow, not gone.
                    seen = s.stats.bytes_in;
                    deadline = now + self.opts.read_timeout;
                }
                if now >= deadline {
                    let why = s
                        .error
                        .clone()
                        .unwrap_or_else(|| "no data from the server".into());
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        why,
                    )));
                }
                s = self
                    .data
                    .wait_timeout(s, (deadline - now).min(Duration::from_millis(500)))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            if s.last_direct == Some(idx.wrapping_sub(1)) {
                // Reading on in order past a direct fetch: that is a new sequential run.
                s.last_direct = None;
                self.redirect(&mut s, offset);
                continue;
            }
            // A far, one-off read: fetch just this block, the pump stays where it is.
            s.last_direct = Some(idx);
            drop(s);
            let block = self.fetch_block(idx, interrupts)?;
            // Served straight from the block: the reader's place stays with playing.
            let from = (offset - idx * self.block()) as usize;
            let n = block.len().saturating_sub(from).min(buf.len());
            buf[..n].copy_from_slice(&block[from..from + n]);
            s = self.lock();
            let keep = s.read_pos / self.block();
            s.cache.put(idx, block, keep);
            if n > 0 {
                return Ok(n);
            }
        }
    }

    /// How long the pump's socket may sit silent before it reconnects: well short of
    /// `read_timeout`, so a link that died without a word (Wi-Fi roaming, a dropped mobile
    /// connection) is replaced while the reader still waits. A slow link that keeps sending
    /// never hits it: the limit is per read.
    fn pump_timeout(&self) -> Duration {
        self.opts.read_timeout.min(PUMP_SILENCE)
    }

    /// After `failed` was refused: asks for a new link to the file, checks it is the same
    /// file (the same size), and uses it from now on. True when there is a new link to try
    /// (another thread may have just got one).
    fn renew(&self, failed: &Url) -> bool {
        let Some(renew) = self.opts.renew.clone() else {
            return false;
        };
        {
            let mut s = self.lock();
            if s.url != *failed {
                return true;
            }
            if s.cancelled || s.renewed_at.is_some_and(|t| t.elapsed() < RENEW_EVERY) {
                return false;
            }
            s.renewed_at = Some(Instant::now());
        }
        let fresh = (renew.0)().and_then(|link| self.locate(&link));
        let mut s = self.lock();
        match fresh {
            Ok(url) => {
                s.url = url;
                s.refused = None;
                s.stats.reconnects += 1;
                true
            }
            Err(e) => {
                s.error = Some(format!("renewing the link: {e}"));
                false
            }
        }
    }

    /// Where `link` ends up after redirects, when it serves this same file.
    fn locate(&self, link: &str) -> Result<Url> {
        let mut url = Url::parse(link)?;
        for _ in 0..5 {
            let reply = Request {
                url: &url,
                headers: &self.opts.headers,
                from: 0,
                to: Some(0),
                connect_timeout: self.opts.connect_timeout,
                read_timeout: self.opts.read_timeout,
            }
            .exchange(|_| {})?;
            match reply {
                Reply::Body(mut r) => {
                    if r.total != Some(self.len) {
                        return Err(Error::Refused("the new link is to another file".into()));
                    }
                    let mut b = [0u8; 1];
                    let _ = r.read_into(&mut b);
                    return Ok(url);
                }
                Reply::Moved(to) => url = url.join(&to)?,
            }
        }
        Err(Error::Http("too many redirects".into()))
    }

    /// Fetches one block by itself. A connection that drops part-way is resumed from the byte it
    /// stopped at; only attempts that bring nothing count towards giving up. An interrupt (or
    /// cancel) after `interrupts` aborts it at once, mid-request too.
    fn fetch_block(&self, idx: u64, interrupts: u64) -> Result<Arc<[u8]>> {
        let from = idx * self.block();
        let to = (from + self.block()).min(self.len) - 1;
        let mut v = vec![0u8; (to - from + 1) as usize];
        let mut got = 0usize;
        let mut retry = Retry::start();
        let id = {
            let mut s = self.lock();
            s.next_direct += 1;
            s.next_direct
        };
        let gone = |s: &State| s.cancelled || s.interrupts != interrupts;
        let result = loop {
            if got == v.len() {
                break Ok(());
            }
            let url = self.lock().url.clone();
            let res = Request {
                url: &url,
                headers: &self.opts.headers,
                from: from + got as u64,
                to: Some(to),
                connect_timeout: self.opts.connect_timeout,
                read_timeout: self.opts.read_timeout,
            }
            .send(|sock| {
                let mut s = self.lock();
                match sock.try_clone() {
                    Ok(c) if !gone(&s) => {
                        s.direct.insert(id, c);
                    }
                    _ => abort(sock),
                }
            })
            .map(|mut r| r.read_into(&mut v[got..]));
            self.lock().direct.remove(&id);
            let failed = match res {
                Ok((n, r)) => {
                    got += n;
                    self.lock().stats.bytes_in += n as u64;
                    if n > 0 {
                        retry = Retry::start();
                    }
                    match r {
                        Err(e) => Some(e),
                        Ok(()) if got < v.len() => Some(Error::Http("short range response".into())),
                        Ok(()) => None,
                    }
                }
                Err(e) => Some(e),
            };
            // Refused for good: perhaps only the link expired.
            let renewed =
                got < v.len() && matches!(failed, Some(Error::Refused(_))) && self.renew(&url);
            let mut s = self.lock();
            if gone(&s) {
                break Err(Error::Cancelled);
            }
            match failed {
                None => {}
                Some(_) if got == v.len() || renewed => {}
                Some(e) => match retry.after(&e) {
                    Some(wait) => {
                        // Waiting where an interrupt or cancel reaches it.
                        let until = Instant::now() + wait;
                        while !gone(&s) {
                            let left = until.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            s = self
                                .data
                                .wait_timeout(s, left)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                    None => break Err(e),
                },
            }
        };
        result.map(|()| Arc::from(v))
    }

    /// The pump thread: keeps one response flowing into the cache.
    fn pump(self: Arc<Self>, mut first: Option<Response>) {
        let mut failures = 0u32;
        let mut seen = 0u64;
        loop {
            // Decide where to read from, and wait while far enough ahead.
            let (gen, from) = {
                let mut s = self.lock();
                loop {
                    if s.cancelled {
                        return;
                    }
                    if s.gen != seen {
                        // Redirected: start over at the new place, no backoff.
                        seen = s.gen;
                        first = None;
                        failures = 0;
                    }
                    let ahead_ok = s.pump_at < s.read_pos + self.ahead(&s);
                    if s.pump_at < self.len && ahead_ok {
                        break;
                    }
                    s = self
                        .wake
                        .wait_timeout(s, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                (s.gen, s.pump_at)
            };
            let url = self.lock().url.clone();
            let resp = match first.take() {
                Some(r) => Ok(r),
                None => Request {
                    url: &url,
                    headers: &self.opts.headers,
                    from,
                    to: None,
                    connect_timeout: self.opts.connect_timeout,
                    read_timeout: self.pump_timeout(),
                }
                .send(|sock| {
                    // Seen from the start: a redirect or cancel aborts a request still waiting
                    // for its answer.
                    let mut s = self.lock();
                    match sock.try_clone() {
                        Ok(c) if s.gen == gen && !s.cancelled => s.pump_sock = Some(c),
                        _ => abort(sock),
                    }
                }),
            };
            let result = resp.and_then(|r| self.drain(r, gen));
            let mut s = self.lock();
            if s.cancelled {
                return;
            }
            if s.gen != gen {
                continue;
            }
            match result {
                Ok(()) => failures = 0,
                Err(Error::Refused(m)) => {
                    drop(s);
                    if self.renew(&url) {
                        continue;
                    }
                    s = self.lock();
                    s.refused = Some(m);
                    self.data.notify_all();
                    return;
                }
                Err(e) => {
                    // A connection that delivered before dropping is a blip, not a dead server:
                    // back off only while nothing gets through.
                    if s.pump_at > from {
                        failures = 0;
                    }
                    failures += 1;
                    s.stats.reconnects += 1;
                    s.error = Some(e.to_string());
                    self.data.notify_all();
                    // Backing off where a redirect or cancel reaches it.
                    let wait = Duration::from_millis((100u64 << failures.min(5)).min(3000));
                    let until = Instant::now() + wait;
                    while s.gen == gen && !s.cancelled {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        s = self
                            .wake
                            .wait_timeout(s, left)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            }
        }
    }

    /// Reads `r` into the cache block by block until it ends, the reader is far behind,
    /// or the pump is redirected (generation changed).
    fn drain(&self, mut r: Response, gen: u64) -> Result<()> {
        {
            let mut s = self.lock();
            if s.gen != gen {
                return Ok(());
            }
            s.pump_sock = r.aborter().ok();
            // The first response was opened with the reader's timeout.
            if let Some(sock) = &s.pump_sock {
                let _ = sock.set_read_timeout(Some(self.pump_timeout()));
            }
            s.error = None;
        }
        let bs = self.block();
        loop {
            let at = r.start + (r.length - r.remaining());
            if r.remaining() == 0 || at >= self.len {
                return Ok(());
            }
            let first = at / bs * bs;
            let end = (first + bs).min(self.len);
            // The block's bytes already in hand, when resuming after a drop.
            let partial = self.lock().partial.take();
            let mut v = match partial {
                Some((f, p)) if f == first && f + p.len() as u64 == at => p,
                _ if at == first => Vec::new(),
                // Mid-block with nothing in hand (never expected): restart at the block.
                _ => {
                    let mut s = self.lock();
                    if s.gen == gen {
                        s.pump_at = first;
                    }
                    return Err(Error::Http("pump lost its place".into()));
                }
            };
            let mut got = v.len();
            v.resize((end - first) as usize, 0);
            // In steps, each counted as it lands: a reader waiting on a slow server sees bytes
            // arriving long before the block is whole, and keeps waiting.
            let res = loop {
                let step = (v.len() - got).min(PROGRESS_STEP);
                let (n, res) = r.read_into(&mut v[got..got + step]);
                got += n;
                {
                    let mut s = self.lock();
                    if s.gen != gen || s.cancelled {
                        return Ok(());
                    }
                    s.stats.bytes_in += n as u64;
                    s.rate_bytes += n as u64;
                }
                self.data.notify_all();
                if res.is_err() || n < step || got == v.len() {
                    break res;
                }
            };
            let mut s = self.lock();
            if s.gen != gen || s.cancelled {
                return Ok(());
            }
            if got == v.len() {
                let keep = s.read_pos / bs;
                s.cache.put(first / bs, Arc::from(v), keep);
                s.pump_at = end;
            } else {
                v.truncate(got);
                s.pump_at = first + v.len() as u64;
                s.partial = Some((first, v));
            }
            let dt = s.rate_at.elapsed();
            if dt >= Duration::from_millis(500) {
                let inst = (s.rate_bytes as f64 / dt.as_secs_f64()) as u64;
                s.stats.rate = if s.stats.rate == 0 {
                    inst
                } else {
                    (s.stats.rate * 3 + inst) / 4
                };
                s.speed = s.stats.rate;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
            if res.is_err() {
                self.data.notify_all();
                return res;
            }
            self.data.notify_all();
            // Far enough ahead: hold the connection open, idle, until the reader catches up.
            let since = Instant::now();
            while s.pump_at >= s.read_pos + self.ahead(&s) {
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if since.elapsed() > Duration::from_secs(30) {
                    // Paused a long time: let the socket go, reopen when needed.
                    s.pump_sock = None;
                    return Ok(());
                }
                s.stats.rate = 0;
                s = self
                    .wake
                    .wait_timeout(s, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                // The idle time is not the link's speed.
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
        }
    }
}
