//! A minimal HTTP/1.1 client: one GET with a byte range, its status and headers, and a body
//! to read. That is all MediaCore needs from it, and doing it ourselves means
//! no hidden buffering between the socket and the cache.
//!
//! With the `tls` feature (the server's own build) it also speaks HTTPS, through rustls on
//! the same blocking socket: shutting that socket down still stops a read on another thread.
//! A short request (a block, an index) that was read to its end leaves its connection idle
//! for the next request to the same server, which then skips the TCP and TLS handshakes.

use shared::error::{Error, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    /// `https`.
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// Path and query, starting with '/'.
    pub path: String,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url> {
        let (tls, rest) = if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else if let Some(r) = s.strip_prefix("https://") {
            if !cfg!(feature = "tls") {
                return Err(Error::unsupported(
                    "https (use the platform source for TLS)",
                ));
            }
            (true, r)
        } else {
            return Err(Error::unsupported(format!("not an http url: {s}")));
        };
        let default_port = if tls { 443 } else { 80 };
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            // [v6]:port
            let end = h
                .find(']')
                .ok_or_else(|| Error::malformed("bad ipv6 host"))?;
            let port = h[end + 1..]
                .strip_prefix(':')
                .map(|p| p.parse())
                .transpose();
            (
                h[..end].to_string(),
                port.map_err(|_| Error::malformed("bad port"))?
                    .unwrap_or(default_port),
            )
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (
                    h.to_string(),
                    p.parse().map_err(|_| Error::malformed("bad port"))?,
                ),
                None => (hostport.to_string(), default_port),
            }
        };
        if host.is_empty() {
            return Err(Error::malformed("empty host"));
        }
        Ok(Url {
            tls,
            host,
            port,
            path: path.to_string(),
        })
    }

    fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.tls { 443 } else { 80 } {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }
}

/// A response whose body is being read from the socket.
pub struct Response {
    /// Size of the whole file, from Content-Range (or Content-Length for a 200).
    pub total: Option<u64>,
    /// The server sends parts of the file (a 206, or `Accept-Ranges: bytes`).
    pub ranges: bool,
    /// It came over a connection that was open already.
    pub kept: bool,
    /// Taken back into the pool when the body was read to its end (see `Drop`).
    body: Option<BufReader<Conn>>,
    left: u64,
    /// Where the connection goes back to, when the server lets it stay open.
    reuse: Option<PoolKey>,
}

impl Response {
    /// Reads body bytes; 0 at the end of the body.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        // Clamped in u64 first: on 32-bit ARM `as usize` would wrap a big remainder.
        let want = self.left.min(buf.len() as u64) as usize;
        let body = self.body.as_mut().ok_or(Error::Cancelled)?;
        let n = body.read(&mut buf[..want])?;
        if n == 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "body ended early",
            )));
        }
        self.left -= n as u64;
        Ok(n)
    }

    /// Reads until `buf` is full, the body ends, or the connection fails. Returns how much
    /// arrived either way (a dropped connection still delivered those bytes), and the failure.
    pub fn read_into(&mut self, buf: &mut [u8]) -> (usize, Result<()>) {
        let mut got = 0;
        while got < buf.len() {
            match self.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => return (got, Err(e)),
            }
        }
        (got, Ok(()))
    }

    pub fn remaining(&self) -> u64 {
        self.left
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        // Read to its end with nothing left over: the next request may use it.
        if let (0, Some(key), Some(body)) = (self.left, self.reuse.take(), self.body.take()) {
            if body.buffer().is_empty() {
                pool_put(key, body);
            }
        }
    }
}

/// The socket a response comes over: plain, or TLS on top of it.
enum Conn {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Conn {
    /// The TCP socket underneath: to abort from elsewhere, or set timeouts on.
    fn tcp(&self) -> &TcpStream {
        match self {
            Conn::Plain(s) => s,
            #[cfg(feature = "tls")]
            Conn::Tls(t) => &t.sock,
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Conn::Tls(t) => t.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Conn::Tls(t) => t.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            Conn::Tls(t) => t.flush(),
        }
    }
}

/// One TLS setup for the whole process: the root certificates, and the session tickets that
/// let a reconnect to the same server skip most of the handshake.
#[cfg(feature = "tls")]
fn tls_config() -> std::sync::Arc<rustls::ClientConfig> {
    use std::sync::{Arc, OnceLock};
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            // ring, not aws-lc-rs: pure Rust plus a little C, nothing to install to build it.
            // rustls nudges towards aws-lc-rs for post-quantum key exchange, which a
            // film's bytes don't need.
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("ring supports the default TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// Where a server was when a connection to it last worked.
struct Known {
    host: String,
    port: u16,
    addr: SocketAddr,
    worked: Instant,
    /// It didn't answer last time: the next connection asks for the name again.
    doubt: bool,
}

/// How long an address is good for after it last worked, and how many are remembered.
const KNOWN_FOR: Duration = Duration::from_secs(600);
const KNOWN_MAX: usize = 32;

static KNOWN: Mutex<Vec<Known>> = Mutex::new(Vec::new());

fn known() -> std::sync::MutexGuard<'static, Vec<Known>> {
    KNOWN.lock().unwrap_or_else(|p| p.into_inner())
}

/// The address to try without asking for the name. While the internet is out, asking can hang
/// for many seconds, and still does when the line is back.
fn remembered(host: &str, port: u16) -> Option<SocketAddr> {
    let mut all = known();
    all.retain(|k| k.worked.elapsed() < KNOWN_FOR);
    let k = all.iter_mut().find(|k| k.host == host && k.port == port)?;
    (!std::mem::take(&mut k.doubt)).then_some(k.addr)
}

fn doubt(host: &str, port: u16) {
    let mut all = known();
    if let Some(k) = all.iter_mut().find(|k| k.host == host && k.port == port) {
        k.doubt = true;
    }
}

fn remember(host: &str, port: u16, addr: SocketAddr) {
    let mut all = known();
    all.retain(|k| k.host != host || k.port != port);
    if all.len() >= KNOWN_MAX {
        all.remove(0);
    }
    all.push(Known {
        host: host.to_string(),
        port,
        addr,
        worked: Instant::now(),
        doubt: false,
    });
}

/// A TCP connection to `url`'s server: where it was last time, else every address the name
/// has, in order (an IPv6 one that doesn't answer falls to IPv4).
fn reach(url: &Url, timeout: Duration) -> Result<TcpStream> {
    let (host, port) = (url.host.as_str(), url.port);
    if let Some(addr) = remembered(host, port) {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(sock) => {
                remember(host, port, addr);
                return Ok(sock);
            }
            Err(e) => {
                doubt(host, port);
                // No answer at all: the line may be out. Whoever tries next asks for the name.
                if e.kind() == std::io::ErrorKind::TimedOut {
                    return Err(e.into());
                }
            }
        }
    }
    let mut last = Error::Http(format!("no address for {host}"));
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(sock) => {
                remember(host, port, addr);
                return Ok(sock);
            }
            Err(e) => last = e.into(),
        }
    }
    Err(last)
}

/// Opens a connection to `url`'s server, then TLS for https. `connected` sees the TCP socket
/// as soon as there is one, so a handshake that hangs can be cut off too.
fn connect(url: &Url, timeout: Duration, connected: &mut dyn FnMut(&TcpStream)) -> Result<Conn> {
    let sock = reach(url, timeout)?;
    connected(&sock);
    sock.set_nodelay(true)?;
    if !url.tls {
        return Ok(Conn::Plain(sock));
    }
    #[cfg(feature = "tls")]
    {
        let name = rustls::pki_types::ServerName::try_from(url.host.clone())
            .map_err(|_| Error::malformed(format!("bad host name {}", url.host)))?;
        let conn = rustls::ClientConnection::new(tls_config(), name)
            .map_err(|e| Error::Http(format!("tls: {e}")))?;
        // The handshake runs on the first write, under the socket's timeouts.
        Ok(Conn::Tls(Box::new(rustls::StreamOwned::new(conn, sock))))
    }
    #[cfg(not(feature = "tls"))]
    Err(Error::unsupported("https"))
}

/// Which server an idle connection talks to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PoolKey {
    tls: bool,
    host: String,
    port: u16,
}

impl PoolKey {
    fn of(url: &Url) -> PoolKey {
        PoolKey {
            tls: url.tls,
            host: url.host.to_ascii_lowercase(),
            port: url.port,
        }
    }
}

/// Idle connections kept at most to one server: a few per film being played is plenty.
const POOL_MAX: usize = 8;
/// An idle connection older than this is dropped: servers close theirs after about as long.
const POOL_IDLE: Duration = Duration::from_secs(20);

static POOL: Mutex<Vec<(PoolKey, BufReader<Conn>, Instant)>> = Mutex::new(Vec::new());

fn pool() -> std::sync::MutexGuard<'static, Vec<(PoolKey, BufReader<Conn>, Instant)>> {
    POOL.lock().unwrap_or_else(|p| p.into_inner())
}

fn pool_put(key: PoolKey, body: BufReader<Conn>) {
    let mut p = pool();
    p.retain(|(_, _, at)| at.elapsed() < POOL_IDLE);
    let mut same = p.iter().enumerate().filter(|(_, (k, _, _))| *k == key);
    if let (Some((oldest, _)), true) = (same.next(), same.count() + 1 >= POOL_MAX) {
        p.remove(oldest);
    }
    p.push((key, body, Instant::now()));
}

/// An idle connection to `key`'s server that is still open: the one unused for longest, so that
/// they all stay in use and none grows too old.
fn pool_take(key: &PoolKey) -> Option<BufReader<Conn>> {
    loop {
        let (body, at) = {
            let mut p = pool();
            let i = p.iter().position(|(k, _, _)| k == key)?;
            let (_, body, at) = p.remove(i);
            (body, at)
        };
        if at.elapsed() < POOL_IDLE && still_open(body.get_ref().tcp()) {
            return Some(body);
        }
    }
}

/// When each server was asked for something, over the last minute.
static ASKED: Mutex<Vec<(PoolKey, VecDeque<Instant>)>> = Mutex::new(Vec::new());
const A_MINUTE: Duration = Duration::from_secs(60);

fn asked() -> std::sync::MutexGuard<'static, Vec<(PoolKey, VecDeque<Instant>)>> {
    let mut all = ASKED.lock().unwrap_or_else(|p| p.into_inner());
    for (_, times) in all.iter_mut() {
        while times.front().is_some_and(|t| t.elapsed() >= A_MINUTE) {
            times.pop_front();
        }
    }
    all.retain(|(_, times)| !times.is_empty());
    all
}

/// How many requests the server of `url` got from us within the last minute.
pub fn asked_lately(url: &Url) -> usize {
    let key = PoolKey::of(url);
    let all = asked();
    all.iter().find(|(k, _)| *k == key).map_or(0, |a| a.1.len())
}

fn count_request(key: &PoolKey) {
    let mut all = asked();
    let now = Instant::now();
    match all.iter_mut().find(|(k, _)| k == key) {
        Some((_, times)) => times.push_back(now),
        None => all.push((key.clone(), VecDeque::from([now]))),
    }
}

/// An idle connection set aside for one request. Unused, it goes back.
pub struct Kept(Option<(PoolKey, BufReader<Conn>)>);

impl Kept {
    /// One to the server of `url`, when there is any.
    pub fn claim(url: &Url) -> Option<Kept> {
        let key = PoolKey::of(url);
        let body = pool_take(&key)?;
        Some(Kept(Some((key, body))))
    }

    /// How many there are.
    pub fn count(url: &Url) -> usize {
        let key = PoolKey::of(url);
        let fresh = |at: &Instant| at.elapsed() < POOL_IDLE;
        let p = pool();
        p.iter().filter(|(k, _, at)| *k == key && fresh(at)).count()
    }

    fn leading_to(mut self, key: &PoolKey) -> Option<BufReader<Conn>> {
        let (_, body) = self.0.take_if(|(k, _)| k == key)?;
        Some(body)
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some((key, body)) = self.0.take() {
            pool_put(key, body);
        }
    }
}

/// An idle connection has nothing to read: anything there (the end, or a TLS goodbye)
/// means the server is done with it.
fn still_open(sock: &TcpStream) -> bool {
    if sock.set_nonblocking(true).is_err() {
        return false;
    }
    let idle =
        matches!(sock.peek(&mut [0u8; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
    sock.set_nonblocking(false).is_ok() && idle
}

impl Url {
    /// Where a `Location` header points, from this URL: absolute, on another host
    /// (`//host/path`), a path on this host, or a path next to this one (`b`, `../b`).
    pub fn join(&self, location: &str) -> Result<Url> {
        let location = location.split('#').next().unwrap_or_default();
        if location.starts_with("http://") || location.starts_with("https://") {
            return Url::parse(location);
        }
        if let Some(rest) = location.strip_prefix("//") {
            let scheme = if self.tls { "https" } else { "http" };
            return Url::parse(&format!("{scheme}://{rest}"));
        }
        let path = if location.starts_with('/') {
            location.to_string()
        } else if location.is_empty() || location.starts_with('?') {
            let here = self.path.split('?').next().unwrap_or("/");
            format!("{here}{location}")
        } else {
            // Next to this one: in the same folder, the query dropped.
            let here = self.path.split('?').next().unwrap_or("/");
            let dir = &here[..here.rfind('/').map_or(0, |i| i + 1)];
            format!("/{}{location}", dir.trim_start_matches('/'))
        };
        Ok(Url {
            path: tidy_path(&path),
            ..self.clone()
        })
    }

    /// The same server: what is sent to one (the device key) may go to the other.
    pub fn same_server(&self, other: &Url) -> bool {
        self.tls == other.tls
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
    }
}

/// Resolves `.` and `..` in a path (its query left alone); `..` never climbs above `/`.
fn tidy_path(path: &str) -> String {
    let (p, query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };
    let mut out: Vec<&str> = Vec::new();
    let segs: Vec<&str> = p.split('/').skip(1).collect();
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        match *seg {
            "." => {
                if last {
                    out.push("");
                }
            }
            ".." => {
                out.pop();
                if last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let mut s = format!("/{}", out.join("/"));
    if let Some(q) = query {
        s.push('?');
        s.push_str(q);
    }
    s
}

pub struct Request<'a> {
    pub url: &'a Url,
    pub headers: &'a [(String, String)],
    /// First byte wanted.
    pub from: u64,
    /// Last byte wanted (inclusive), or open-ended.
    pub to: Option<u64>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

/// What a request got back: the body, or where the file moved to.
pub enum Reply {
    Body(Response),
    Moved(String),
}

impl Request<'_> {
    /// Sends the request on `kept`, when it leads to the right server, else on a new
    /// connection. An idle connection the server closed meanwhile fails before any answer; the
    /// request then goes again on a new connection.
    pub fn exchange(
        &self,
        kept: Option<Kept>,
        mut connected: impl FnMut(&TcpStream),
    ) -> Result<Reply> {
        let key = PoolKey::of(self.url);
        if let Some(body) = kept.and_then(|k| k.leading_to(&key)) {
            connected(body.get_ref().tcp());
            match self.exchange_on(body, &key, true) {
                // Gone before answering: the server had closed it. A timeout is a slow server.
                Err(Error::Io(e)) if !is_slow(&e) => {}
                Err(Error::Http(m))
                    if m.starts_with("bad status line") || m == "headers ended early" => {}
                done => return done,
            }
        }
        let conn = connect(self.url, self.connect_timeout, &mut connected)?;
        self.exchange_on(BufReader::with_capacity(256 * 1024, conn), &key, false)
    }

    fn exchange_on(&self, mut body: BufReader<Conn>, key: &PoolKey, kept: bool) -> Result<Reply> {
        let sock = body.get_ref().tcp();
        sock.set_read_timeout(Some(self.read_timeout))?;
        sock.set_write_timeout(Some(self.connect_timeout))?;

        let range = match self.to {
            Some(to) => format!("bytes={}-{}", self.from, to),
            None => format!("bytes={}-", self.from),
        };
        // A request for the rest of the file is cut off when the reader moves: its connection
        // can't be used again, so the server needn't keep it.
        let connection = if self.to.is_some() {
            "keep-alive"
        } else {
            "close"
        };
        let mut head = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: {}\r\nAccept-Encoding: identity\r\nUser-Agent: CorePlayer/0.1\r\nConnection: {connection}\r\n",
            self.url.path,
            self.url.host_header(),
            range
        );
        for (k, v) in self.headers {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        count_request(key);
        {
            let conn = body.get_mut();
            conn.write_all(head.as_bytes())?;
            conn.flush()?;
        }

        let head = Head::read(&mut body)?;
        let status = head.status;
        let keep = head.keep && self.to.is_some();
        let content_range = head.get("content-range").and_then(parse_content_range);
        let is_bytes = |v: &str| v.eq_ignore_ascii_case("bytes");
        let accepts_ranges = head.get("accept-ranges").is_some_and(is_bytes);

        match status {
            206 => {}
            200 if self.from == 0 => {}
            200 => return Err(Error::Http("server ignores byte ranges".into())),
            416 => return Err(Error::Eof),
            301 | 302 | 303 | 307 | 308 => {
                let location = head.get("location").map(str::to_string);
                return location
                    .map(Reply::Moved)
                    .ok_or_else(|| Error::Http(format!("{status} without Location")));
            }
            401 | 403 => {
                return Err(Error::Refused(format!(
                    "{status}: this device is not allowed"
                )))
            }
            404 | 410 => return Err(Error::Refused(format!("{status}: the file is gone"))),
            s => return Err(Error::Http(format!("status {s}"))),
        }
        if head.chunked() {
            return Err(Error::Http("chunked body on a media file".into()));
        }
        let length = head
            .length()
            .ok_or_else(|| Error::Http("no Content-Length".into()))?;
        let total = match (status, content_range) {
            (206, Some((s, e, t))) => {
                // Exactly the bytes asked for, or the reader would take one place for another.
                let fits = s == self.from
                    && e >= s
                    && length == e - s + 1
                    && self.to.is_none_or(|to| e <= to)
                    && t.is_none_or(|t| e < t);
                if !fits {
                    // Broken, not busy: asking again would bring the same.
                    return Err(Error::unsupported(format!(
                        "server sent bytes {s}-{e} ({length} bytes) when asked from {}",
                        self.from
                    )));
                }
                t
            }
            (206, None) => return Err(Error::Http("206 without Content-Range".into())),
            _ => Some(length),
        };
        Ok(Reply::Body(Response {
            total,
            ranges: status == 206 || accepts_ranges,
            kept,
            body: Some(body),
            left: length,
            reuse: keep.then(|| key.clone()),
        }))
    }
}

/// What a server says before the body.
struct Head {
    status: u16,
    /// It leaves the connection open for another request.
    keep: bool,
    /// Names in lower case.
    headers: Vec<(String, String)>,
}

impl Head {
    fn read(from: &mut impl BufRead) -> Result<Head> {
        let mut line = String::new();
        from.read_line(&mut line)?;
        let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok());
        let status = status.ok_or_else(|| Error::Http(format!("bad status line {line:?}")))?;
        // HTTP/1.1 keeps the connection open unless the server says otherwise.
        let mut keep = line.starts_with("HTTP/1.1");
        let mut headers = Vec::new();
        loop {
            line.clear();
            if from.read_line(&mut line)? == 0 {
                return Err(Error::Http("headers ended early".into()));
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let Some((k, v)) = l.split_once(':') else {
                continue;
            };
            headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
        }
        let head = Head {
            status,
            keep: false,
            headers,
        };
        let says = head.get("connection").unwrap_or_default();
        keep &= !says.to_ascii_lowercase().contains("close");
        Ok(Head { keep, ..head })
    }

    fn get(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(k, _)| k == name)?;
        Some(&found.1)
    }

    fn length(&self) -> Option<u64> {
        self.get("content-length")?.parse().ok()
    }

    fn chunked(&self) -> bool {
        let how = self.get("transfer-encoding").unwrap_or_default();
        how.to_ascii_lowercase().contains("chunked")
    }
}

/// A question for a site, answered in one piece: a list, a link, a picture.
pub struct Question<'a> {
    pub url: Url,
    /// Only for this server, not for one it sends us on to.
    pub headers: Vec<(&'a str, String)>,
    /// What is sent along, and its `Content-Type`.
    pub body: Option<(String, Vec<u8>)>,
    /// How long the whole of it may take.
    pub patience: Duration,
}

/// The longest answer taken.
const LONGEST_ANSWER: u64 = 64 << 20;
/// How often a site may send us on.
const MOVES: usize = 5;

impl Question<'_> {
    /// The status, and what was said.
    pub fn answer(mut self) -> Result<(u16, Vec<u8>)> {
        let until = Instant::now() + self.patience;
        for _ in 0..=MOVES {
            let (head, said) = self.exchange(until)?;
            let next = match (head.status, head.get("location")) {
                (301 | 302 | 303 | 307 | 308, Some(to)) => self.url.join(to)?,
                (status, _) => return Ok((status, said)),
            };
            if !matches!(head.status, 307 | 308) {
                self.body = None;
            }
            if !next.same_server(&self.url) {
                self.headers.clear();
            }
            self.url = next;
        }
        Err(Error::Http("sent on too many times".into()))
    }

    fn exchange(&self, until: Instant) -> Result<(Head, Vec<u8>)> {
        let key = PoolKey::of(&self.url);
        // Something sent along may do something there: never on a connection that could turn
        // out closed, when nobody knows whether it arrived.
        if let Some(mut conn) = self.body.is_none().then(|| pool_take(&key)).flatten() {
            match self.exchange_on(&mut conn, until) {
                Err(Error::Io(e)) if !is_slow(&e) => {}
                Err(Error::Http(m))
                    if m.starts_with("bad status line") || m == "headers ended early" => {}
                done => return done.inspect(|(head, _)| give_back(head, key, conn)),
            }
        }
        let conn = connect(&self.url, left(until)?, &mut |_| {})?;
        let mut conn = BufReader::with_capacity(16 << 10, conn);
        let done = self.exchange_on(&mut conn, until)?;
        give_back(&done.0, key, conn);
        Ok(done)
    }

    fn exchange_on(&self, conn: &mut BufReader<Conn>, until: Instant) -> Result<(Head, Vec<u8>)> {
        let method = if self.body.is_some() { "POST" } else { "GET" };
        let mut head = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nUser-Agent: core-engine\r\n",
            self.url.path,
            self.url.host_header(),
        );
        for (k, v) in &self.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some((kind, body)) = &self.body {
            let length = body.len();
            head.push_str(&format!(
                "Content-Type: {kind}\r\nContent-Length: {length}\r\n"
            ));
        }
        head.push_str("\r\n");
        count_request(&PoolKey::of(&self.url));
        let time = |conn: &BufReader<Conn>| -> Result<()> {
            let sock = conn.get_ref().tcp();
            sock.set_read_timeout(Some(left(until)?))?;
            Ok(sock.set_write_timeout(Some(left(until)?))?)
        };
        time(conn)?;
        let body = self.body.as_ref().map_or(&[][..], |(_, b)| b);
        conn.get_mut()
            .write_all(&[head.as_bytes(), body].concat())?;
        conn.get_mut().flush()?;
        let mut head = Head::read(conn)?;
        let mut said = Vec::new();
        let mut take = |conn: &mut BufReader<Conn>, mut n: u64| -> Result<()> {
            if said.len() as u64 + n > LONGEST_ANSWER {
                return Err(Error::Http("the answer is too long".into()));
            }
            while n > 0 {
                time(conn)?;
                let here = conn.fill_buf()?;
                let some = here.len().min(n as usize);
                if some == 0 {
                    return Err(Error::Http("the answer ended early".into()));
                }
                said.extend_from_slice(&here[..some]);
                conn.consume(some);
                n -= some as u64;
            }
            Ok(())
        };
        if head.chunked() {
            let mut line = String::new();
            loop {
                time(conn)?;
                line.clear();
                conn.read_line(&mut line)?;
                let size = line.split(';').next().unwrap_or("").trim();
                let size = u64::from_str_radix(size, 16);
                let size = size.map_err(|_| Error::Http("a bad chunk".into()))?;
                if size == 0 {
                    break;
                }
                take(conn, size)?;
                conn.read_line(&mut line)?;
            }
            // What may follow the last chunk ends with an empty line.
            loop {
                line.clear();
                if conn.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
                    break;
                }
            }
        } else if let Some(n) = head.length() {
            take(conn, n)?;
        } else if !matches!(head.status, 204 | 304) {
            // It ends when the server hangs up.
            head.keep = false;
            time(conn)?;
            conn.take(LONGEST_ANSWER).read_to_end(&mut said)?;
        }
        Ok((head, said))
    }
}

/// How much of its time a question has left.
fn left(until: Instant) -> Result<Duration> {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Error::Io(std::io::ErrorKind::TimedOut.into()));
    }
    Ok(left)
}

fn is_slow(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    matches!(e.kind(), TimedOut | WouldBlock)
}

fn give_back(head: &Head, key: PoolKey, conn: BufReader<Conn>) {
    if head.keep && conn.buffer().is_empty() {
        pool_put(key, conn);
    }
}

/// `bytes 0-99/1234` → (0, 99, Some(1234)); `bytes 0-99/*` → total unknown.
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let v = v.strip_prefix("bytes")?.trim();
    let (range, total) = v.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    Some((
        a.trim().parse().ok()?,
        b.trim().parse().ok()?,
        total.trim().parse().ok(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_reached_before_is_found_without_asking_for_its_name() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = server.local_addr().unwrap();
        // A name nobody can look up, as when the internet is out.
        let url = Url::parse(&format!("http://films.invalid:{}/f", at.port())).unwrap();
        let soon = Duration::from_secs(2);
        remember(&url.host, url.port, at);
        assert_eq!(reach(&url, soon).unwrap().peer_addr().unwrap(), at);
        // It didn't answer: one connection asks for the name, the next tries there again.
        doubt(&url.host, url.port);
        assert_eq!(remembered(&url.host, url.port), None);
        assert_eq!(remembered(&url.host, url.port), Some(at));
        assert_eq!(remembered(&url.host, url.port + 1), None);
    }

    #[test]
    fn one_servers_idle_connections_never_push_out_anothers() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = server.local_addr().unwrap();
        let key = |host: &str| PoolKey {
            tls: false,
            host: host.into(),
            port: at.port(),
        };
        let put = |host: &str| {
            let sock = TcpStream::connect(at).unwrap();
            pool_put(key(host), BufReader::new(Conn::Plain(sock)));
        };
        put("quiet.invalid");
        for _ in 0..POOL_MAX + 3 {
            put("busy.invalid");
        }
        let idle = |host: &str| pool().iter().filter(|(k, _, _)| *k == key(host)).count();
        assert_eq!(idle("quiet.invalid"), 1);
        assert_eq!(idle("busy.invalid"), POOL_MAX);
    }

    /// A site that says these, one for each request, on as few connections as it can. It
    /// tells what it was asked, and on which connection.
    fn site(answers: Vec<String>) -> (Url, std::sync::mpsc::Receiver<(usize, String)>) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a", server.local_addr().unwrap());
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut answers = answers.into_iter().peekable();
            for (n, sock) in server.incoming().enumerate() {
                let mut sock = BufReader::new(sock.unwrap());
                while answers.peek().is_some() {
                    let mut asked = String::new();
                    while !asked.ends_with("\r\n\r\n") {
                        if sock.read_line(&mut asked).unwrap_or(0) == 0 {
                            break;
                        }
                    }
                    if asked.is_empty() {
                        break;
                    }
                    let length = asked
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "));
                    let mut body = vec![0; length.map_or(0, |l| l.parse().unwrap())];
                    sock.read_exact(&mut body).unwrap();
                    asked.push_str(std::str::from_utf8(&body).unwrap());
                    let _ = tell.send((n, asked));
                    let answer = answers.next().unwrap();
                    sock.get_mut().write_all(answer.as_bytes()).unwrap();
                    if !answer.contains("Content-Length") && !answer.contains("chunked") {
                        break;
                    }
                }
            }
        });
        (Url::parse(&url).unwrap(), told)
    }

    fn question(url: &Url) -> Question<'_> {
        Question {
            url: url.clone(),
            headers: vec![("Authorization", "Bearer k".into())],
            body: None,
            patience: Duration::from_secs(5),
        }
    }

    #[test]
    fn questions_to_one_site_share_a_connection() {
        let (url, told) = site(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".into(),
            "HTTP/1.1 404 No\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n".into(),
            "HTTP/1.1 302 On\r\nLocation: /b\r\nContent-Length: 0\r\n\r\n".into(),
            "HTTP/1.1 200 OK\r\n\r\nto the end".into(),
        ]);
        assert_eq!(question(&url).answer().unwrap(), (200, b"hi".to_vec()));
        assert_eq!(question(&url).answer().unwrap(), (404, b"abcde".to_vec()));
        assert_eq!(
            question(&url).answer().unwrap(),
            (200, b"to the end".to_vec())
        );
        let asked: Vec<_> = told.iter().take(4).collect();
        assert!(asked.iter().all(|(conn, _)| *conn == 0), "{asked:?}");
        assert!(asked[3].1.starts_with("GET /b ") && asked[3].1.contains("Bearer k"));
    }

    #[test]
    fn what_is_sent_along_arrives_and_a_key_stays_with_its_site() {
        let (other, told_other) = site(vec!["HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into()]);
        let port = other.port;
        let moved = format!(
            "HTTP/1.1 302 On\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\n\r\n"
        );
        let (url, told) = site(vec![moved]);
        let mut q = question(&url);
        q.body = Some(("application/json".into(), b"{}".to_vec()));
        assert_eq!(q.answer().unwrap(), (200, vec![]));
        let sent = told.recv().unwrap().1;
        assert!(sent.starts_with("POST /a ") && sent.ends_with("\r\n\r\n{}"));
        let there = told_other.recv().unwrap().1;
        assert!(there.starts_with("GET / ") && !there.contains("Bearer"));
    }

    #[test]
    fn parses_urls() {
        let u = Url::parse("http://10.0.0.5:8780/api/v1/stream/abc?v=light").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("10.0.0.5", 8780, "/api/v1/stream/abc?v=light")
        );
        let u = Url::parse("http://media.local").unwrap();
        assert_eq!((u.port, u.path.as_str()), (80, "/"));
        let u = Url::parse("http://[fd00::1]:81/x").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("fd00::1", 81));
        let u = Url::parse("https://cdn.example.com/f?t=1");
        if cfg!(feature = "tls") {
            let u = u.unwrap();
            assert!(u.tls);
            assert_eq!(
                (u.port, u.host_header()),
                (443, "cdn.example.com".to_string())
            );
            let moved = u.join("//other.example.com/g").unwrap();
            assert!(moved.tls && !u.same_server(&moved));
        } else {
            assert!(u.is_err());
        }
    }

    #[test]
    fn joins_redirects() {
        let u = Url::parse("http://10.0.0.5:8780/a/b?x=1").unwrap();
        assert_eq!(u.join("/c").unwrap().path, "/c");
        assert_eq!(u.join("/c").unwrap().port, 8780);
        assert_eq!(u.join("http://10.0.0.6/d").unwrap().host, "10.0.0.6");
        let other = u.join("//10.0.0.7:81/f?k=2").unwrap();
        assert_eq!((other.host.as_str(), other.port), ("10.0.0.7", 81));
        assert_eq!(other.path, "/f?k=2");
        assert_eq!(u.join("e").unwrap().path, "/a/e");
        assert_eq!(u.join("../e?y=2").unwrap().path, "/e?y=2");
        assert_eq!(u.join("../../../e").unwrap().path, "/e");
        assert_eq!(u.join("./g/./h#top").unwrap().path, "/a/g/h");
        assert_eq!(u.join("?z=3").unwrap().path, "/a/b?z=3");
        assert!(u.same_server(&u.join("/c").unwrap()));
        assert!(!u.same_server(&other));
    }

    #[test]
    fn parses_content_range() {
        assert_eq!(
            parse_content_range("bytes 10-19/100"),
            Some((10, 19, Some(100)))
        );
        assert_eq!(parse_content_range("bytes 10-19/*"), Some((10, 19, None)));
    }
}
