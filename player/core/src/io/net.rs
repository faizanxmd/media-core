//! A file on the engine, read over HTTP.
//!
//! One background "pump" keeps a single long response open and pours it into the block cache,
//! staying `read_ahead` bytes ahead of the reader. That is the fastest way to move a film over a
//! LAN: one TCP stream, no request per chunk. Reads that land far from the pump (an MKV's index
//! at the end of the file) are fetched directly as one short range, without moving the pump.
//! A seek moves the pump (`will_read`). When the network drops, the pump reconnects where it was
//! with a short backoff; readers simply wait, so a blip never reaches the screen.

use super::cache::BlockCache;
use super::http::{abort, Reply, Request, Response, Url};
use super::{ByteSource, SourceStats};
use crate::error::{Error, Result};
use std::net::TcpStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// How long a server that fails outright (busy, restarting, unreachable) is tried again
/// before the error counts: long enough for the engine to restart under a viewer.
const RETRY_FOR: Duration = Duration::from_secs(8);
/// The pump counts what it reads in steps this big (a block can take seconds on a slow link).
const PROGRESS_STEP: usize = 16 << 10;

/// Backoff for one request that keeps failing.
#[derive(Default)]
struct Retry {
    since: Option<Instant>,
    n: u32,
}

impl Retry {
    /// After a failed attempt: how long to wait before the next one, or None to give up.
    fn after(&mut self, e: &Error) -> Option<Duration> {
        if !e.is_transient() {
            return None;
        }
        if self.since.get_or_insert_with(Instant::now).elapsed() >= RETRY_FOR {
            return None;
        }
        self.n += 1;
        Some(Duration::from_millis((100u64 << self.n.min(4)).min(1600)))
    }
}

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
        }
    }
}

pub struct HttpSource {
    inner: Arc<Inner>,
}

struct Inner {
    url: Url,
    opts: HttpOptions,
    len: u64,
    state: Mutex<State>,
    /// Signalled when a block lands, the pump fails, or the source is cancelled.
    data: Condvar,
    /// Signalled when the reader moves (the pump may run again) or the pump is redirected.
    wake: Condvar,
}

struct State {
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
    /// Last block fetched directly; a read of the next one means a new sequential run.
    last_direct: Option<u64>,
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
        let mut retry = Retry::default();
        let first = loop {
            // Credentials go only to the server they were given for.
            let headers: Vec<(String, String)> = if url.same_server(&asked) {
                opts.headers.clone()
            } else {
                private_dropped(&opts.headers)
            };
            let r = Request {
                url: &url,
                headers: &headers,
                from: 0,
                to: None,
                connect_timeout: opts.connect_timeout,
                read_timeout: opts.read_timeout,
            }
            .exchange(|_| {});
            let r = match r {
                Ok(r) => r,
                Err(e) => match retry.after(&e) {
                    Some(wait) => {
                        thread::sleep(wait);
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
                cache: BlockCache::new(opts.block, opts.cache),
                pump_at: 0,
                gen: 0,
                pump_sock: first.aborter().ok(),
                partial: None,
                read_pos: 0,
                last_direct: None,
                cancelled: false,
                error: None,
                refused: None,
                interrupts: 0,
                stats: SourceStats::default(),
                rate_at: Instant::now(),
                rate_bytes: 0,
                speed: 0,
            }),
            url,
            opts,
            len,
            data: Condvar::new(),
            wake: Condvar::new(),
        });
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
        self.data.notify_all();
        self.wake.notify_all();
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
                if offset + n as u64 > s.read_pos {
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
            let block = self.fetch_block(idx)?;
            s = self.lock();
            let keep = s.read_pos / self.block();
            s.cache.put(idx, block, keep);
        }
    }

    /// Fetches one block by itself. A connection that drops part-way is resumed from the byte it
    /// stopped at; only attempts that bring nothing count towards giving up.
    fn fetch_block(&self, idx: u64) -> Result<Arc<[u8]>> {
        let from = idx * self.block();
        let to = (from + self.block()).min(self.len) - 1;
        let mut v = vec![0u8; (to - from + 1) as usize];
        let mut got = 0usize;
        let mut retry = Retry::default();
        while got < v.len() {
            let res = Request {
                url: &self.url,
                headers: &self.opts.headers,
                from: from + got as u64,
                to: Some(to),
                connect_timeout: self.opts.connect_timeout,
                read_timeout: self.opts.read_timeout,
            }
            .send(|_| {})
            .map(|mut r| r.read_into(&mut v[got..]));
            let failed = match res {
                Ok((n, r)) => {
                    got += n;
                    self.lock().stats.bytes_in += n as u64;
                    if n > 0 {
                        retry = Retry::default();
                    }
                    match r {
                        Err(e) => Some(e),
                        Ok(()) if got < v.len() => Some(Error::Http("short range response".into())),
                        Ok(()) => None,
                    }
                }
                Err(e) => Some(e),
            };
            match failed {
                None => {}
                Some(_) if got == v.len() => {}
                Some(e) => match retry.after(&e) {
                    Some(wait) => thread::sleep(wait),
                    None => return Err(e),
                },
            }
            if self.lock().cancelled {
                return Err(Error::Cancelled);
            }
        }
        Ok(Arc::from(v))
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
                    let ahead_ok = s.pump_at < s.read_pos + self.opts.read_ahead as u64;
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
            let resp = match first.take() {
                Some(r) => Ok(r),
                None => Request {
                    url: &self.url,
                    headers: &self.opts.headers,
                    from,
                    to: None,
                    connect_timeout: self.opts.connect_timeout,
                    read_timeout: self.opts.read_timeout,
                }
                .send(|_| {}),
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
                    let wait = Duration::from_millis((100u64 << failures.min(5)).min(3000));
                    drop(s);
                    thread::sleep(wait);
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
            while s.pump_at >= s.read_pos + self.opts.read_ahead as u64 {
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
