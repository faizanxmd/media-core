//! A small HTTP/1.1 server for the apps' API (`entrance`): a thread per connection, keep-alive,
//! bodies by `Content-Length` only, byte ranges for files. Nothing more is needed on a home
//! network, and it keeps the server free of an async runtime.

use crate::doors::packing;
use crate::Handle;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader, IoSlice, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// An idle keep-alive connection is closed after this.
const IDLE: Duration = Duration::from_secs(60);
const MAX_LINE: u64 = 8 << 10;
const MAX_HEADERS: usize = 64;
/// The biggest request body taken.
pub const MAX_BODY: usize = 1 << 20;
/// Cap on simultaneous HTTP connections so a burst can never exhaust OS threads or FDs.
const MAX_HTTP_CONNS: usize = 128;
/// Streaming buffer for `Body::File` (256 KiB: 32x fewer syscalls than `io::copy`'s 8 KiB).
const FILE_COPY_BUF: usize = 256 << 10;

/// Writes two slices with `write_vectored` (one `writev` syscall, zero combined allocation).
fn write_pair(w: &mut impl std::io::Write, a: &[u8], b: &[u8]) -> std::io::Result<()> {
    let mut a = a;
    let mut b = b;
    while !a.is_empty() || !b.is_empty() {
        let n = if a.is_empty() {
            w.write(b)?
        } else if b.is_empty() {
            w.write(a)?
        } else {
            w.write_vectored(&[IoSlice::new(a), IoSlice::new(b)])?
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole response",
            ));
        }
        if n <= a.len() {
            a = &a[n..];
        } else {
            let rem = n - a.len();
            a = &[];
            b = &b[rem..];
        }
    }
    Ok(())
}

pub struct Request {
    pub method: String,
    /// Percent-decoded, without the query.
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub peer: IpAddr,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn query(&self, k: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

pub enum Body {
    Bytes(Arc<Vec<u8>>),
    /// `len` bytes of a file from `start`.
    File {
        file: File,
        start: u64,
        len: u64,
    },
    /// `len` bytes streamed by repeating `chunk` (zero per-request allocation, for `/api/v1/speedtest`).
    Repeat {
        chunk: &'static [u8],
        len: u64,
    },
    /// `len` bytes of a byte source (a cloud file through the cache) from `start`.
    /// `progress` hears the offset reached now and then (where the viewer is).
    Source {
        src: shared::bytes::Source,
        start: u64,
        len: u64,
        progress: Option<Box<dyn FnMut(u64) + Send>>,
    },
}

/// How often `Body::Source` reports where it got to.
const SOURCE_PROGRESS_EVERY: u64 = 4 << 20;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    /// Held until the response is written (an active stream's registration).
    pub(crate) _guard: Option<Box<dyn Send>>,
}

impl Response {
    pub fn new(status: u16, content_type: &str, body: Vec<u8>) -> Response {
        Response::shared(status, content_type, Arc::new(body))
    }

    /// The same bytes for whoever asks, without a copy for each.
    pub fn shared(status: u16, content_type: &str, body: Arc<Vec<u8>>) -> Response {
        Response {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: Body::Bytes(body),
            _guard: None,
        }
    }

    pub fn with_guard(mut self, guard: impl Send + 'static) -> Response {
        self._guard = Some(Box::new(guard));
        self
    }

    pub fn header(mut self, k: &str, v: &str) -> Response {
        self.headers.push((k.into(), v.into()));
        self
    }

    /// A header only for an answer that worked, not for "not found".
    pub fn header_if_served(self, k: &str, v: &str) -> Response {
        if self.status < 300 {
            self.header(k, v)
        } else {
            self
        }
    }

    pub fn text(status: u16, msg: &str) -> Response {
        Response::new(
            status,
            "text/plain; charset=utf-8",
            format!("{msg}\n").into_bytes(),
        )
        .header("X-Content-Type-Options", "nosniff")
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The body's length in bytes.
    pub fn len(&self) -> u64 {
        match &self.body {
            Body::Bytes(b) => b.len() as u64,
            Body::File { len, .. } | Body::Repeat { len, .. } | Body::Source { len, .. } => *len,
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        421 => "Misdirected Request",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// Undoes `%XX` escapes (and `+` as a space in a query); invalid UTF-8 is replaced.
pub fn unescape(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| b.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (hex, b[i]) {
            (Some(v), _) => {
                out.push(v);
                i += 3;
                continue;
            }
            (None, b'+') if plus => out.push(b' '),
            (None, c) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn line(r: &mut impl BufRead) -> Result<Option<String>, u16> {
    let mut buf = Vec::new();
    match r.take(MAX_LINE).read_until(b'\n', &mut buf) {
        Ok(0) => return Ok(None),
        Ok(_) if buf.last() != Some(&b'\n') => return Err(431),
        Ok(_) => {}
        Err(_) => return Ok(None),
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    String::from_utf8(buf).map(Some).map_err(|_| 400)
}

/// The next request on a connection; Ok(None) when the client is done.
pub fn read_request(r: &mut impl BufRead, peer: IpAddr) -> Result<Option<Request>, u16> {
    let mut first = match line(r)? {
        Some(l) => l,
        None => return Ok(None),
    };
    // A blank line between requests is allowed.
    if first.is_empty() {
        first = match line(r)? {
            Some(l) => l,
            None => return Ok(None),
        };
    }
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(400);
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(400);
    }
    let mut headers = Vec::new();
    loop {
        let l = line(r)?.ok_or(400u16)?;
        if l.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(431);
        }
        let (k, v) = l.split_once(':').ok_or(400u16)?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let mut req = Request {
        method: method.to_string(),
        path: unescape(raw_path, false),
        query: raw_query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (unescape(k, true), unescape(v, true))
            })
            .collect(),
        headers,
        body: Vec::new(),
        peer,
    };
    if req.header("transfer-encoding").is_some() {
        return Err(411);
    }
    if let Some(n) = req.header("content-length") {
        let n: usize = n.parse().map_err(|_| 400u16)?;
        if n > MAX_BODY {
            return Err(413);
        }
        req.body = vec![0; n];
        r.read_exact(&mut req.body).map_err(|_| 400u16)?;
    }
    if version == "HTTP/1.0"
        && !req
            .header("connection")
            .is_some_and(|c| c.eq_ignore_ascii_case("keep-alive"))
    {
        req.headers.push(("connection".into(), "close".into()));
    }
    Ok(Some(req))
}

/// Writes a response; for HEAD, everything but the body.
pub fn write_response(
    w: &mut TcpStream,
    head_only: bool,
    resp: Response,
    keep: bool,
) -> std::io::Result<()> {
    let body_len = resp.len();
    let Response {
        status,
        headers,
        body,
        _guard,
    } = resp;
    let mut h = String::with_capacity(256);
    let _ = write!(h, "HTTP/1.1 {status} {}\r\n", reason(status));
    for (k, v) in &headers {
        let _ = write!(h, "{k}: {v}\r\n");
    }
    let _ = write!(h, "Content-Length: {body_len}\r\n");
    if !keep {
        h.push_str("Connection: close\r\n");
    }
    h.push_str("\r\n");
    if head_only {
        w.write_all(h.as_bytes())?;
        return w.flush();
    }
    match body {
        Body::Bytes(b) => {
            write_pair(w, h.as_bytes(), &b)?;
        }
        Body::File {
            mut file,
            start,
            mut len,
        } => {
            use std::io::Seek;
            w.write_all(h.as_bytes())?;
            file.seek(std::io::SeekFrom::Start(start))?;
            let mut buf = vec![0u8; FILE_COPY_BUF.min(len as usize).max(1)];
            while len > 0 {
                let want = (len as usize).min(buf.len());
                let n = file.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(std::io::Error::other("file ended early"));
                }
                w.write_all(&buf[..n])?;
                len -= n as u64;
            }
        }
        Body::Repeat { chunk, mut len } => {
            w.write_all(h.as_bytes())?;
            while len > 0 {
                let n = (len as usize).min(chunk.len());
                w.write_all(&chunk[..n])?;
                len -= n as u64;
            }
        }
        Body::Source {
            src,
            start,
            len,
            mut progress,
        } => {
            w.write_all(h.as_bytes())?;
            src.will_read(start);
            let mut buf = vec![0u8; FILE_COPY_BUF.min(len as usize).max(1)];
            let (mut off, end) = (start, start + len);
            let mut told = start;
            if let Some(p) = progress.as_mut() {
                p(start);
            }
            let res = (|| {
                while off < end {
                    let want = ((end - off) as usize).min(buf.len());
                    let n = src
                        .read_at(off, &mut buf[..want])
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    if n == 0 {
                        return Err(std::io::Error::other("source ended early"));
                    }
                    w.write_all(&buf[..n])?;
                    off += n as u64;
                    if off - told >= SOURCE_PROGRESS_EVERY {
                        told = off;
                        if let Some(p) = progress.as_mut() {
                            p(off);
                        }
                    }
                }
                Ok(())
            })();
            // This reader is done; the cached file carries on for anyone else.
            src.cancel();
            res?;
        }
    }
    w.flush()
}

pub struct Http {
    listener: TcpListener,
    core: Handle,
    stop: Arc<AtomicBool>,
}

/// A running HTTP server.
#[derive(Clone)]
pub struct HttpHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Http {
    /// The apps' API on `addr`, sharing `core`'s library, progress, keys and film cache.
    pub fn bind(addr: impl ToSocketAddrs, core: Handle) -> std::io::Result<Http> {
        Ok(Http {
            listener: TcpListener::bind(addr)?,
            core,
            stop: Arc::default(),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("a bound listener")
    }

    pub fn run(self) {
        let addr = self.local_addr();
        let active = Arc::new(AtomicUsize::new(0));
        for s in self.listener.incoming() {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut s) = s else { continue };
            if active.fetch_add(1, Ordering::AcqRel) >= MAX_HTTP_CONNS {
                active.fetch_sub(1, Ordering::AcqRel);
                let _ = write_response(&mut s, false, Response::text(503, "server busy"), false);
                let _ = s.shutdown(Shutdown::Both);
                continue;
            }
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let guard = Guard(active.clone());
            let core = self.core.clone();
            let _ = std::thread::Builder::new()
                .name("core-engine-http".into())
                .spawn(move || {
                    let _g = guard;
                    connection(&core, addr, s);
                });
        }
    }

    pub fn spawn(self) -> HttpHandle {
        let h = HttpHandle {
            addr: self.local_addr(),
            stop: self.stop.clone(),
        };
        std::thread::Builder::new()
            .name("core-engine-http-accept".into())
            .spawn(move || self.run())
            .expect("a thread");
        h
    }
}

impl HttpHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting; open connections end when idle.
    pub fn shutdown(&self) {
        if self.stop.swap(true, Ordering::AcqRel) {
            return; // Its port may be somebody else's by now.
        }
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

fn connection(core: &Handle, local: SocketAddr, sock: TcpStream) {
    let Ok(peer) = sock.peer_addr() else { return };
    let _ = sock.set_nodelay(true);
    let _ = sock.set_read_timeout(Some(IDLE));
    let Ok(rd) = sock.try_clone() else { return };
    let mut r = BufReader::new(rd);
    let mut w = sock;
    loop {
        let req = match read_request(&mut r, peer.ip()) {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(status) => {
                let _ =
                    write_response(&mut w, false, Response::text(status, reason(status)), false);
                break;
            }
        };
        let keep = !req
            .header("connection")
            .is_some_and(|c| c.eq_ignore_ascii_case("close"));
        let head = req.method == "HEAD";
        let resp = crate::doors::entrance::handle(core, local, &req);
        let resp = packing::pack(&req, resp);
        if write_response(&mut w, head, resp, keep).is_err() || !keep {
            break;
        }
    }
    let _ = w.shutdown(Shutdown::Both);
}

/// The one byte range a request asks for of `size` bytes: `Ok(None)` for the whole (no
/// range, or several), `Err(())` when it can't be served (416).
fn asked_range(req: &Request, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = req.header("range").and_then(|r| r.strip_prefix("bytes=")) else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
    let (a, b) = (a.trim(), b.trim());
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(s), Ok(e)) if s <= e && s < size => Ok(Some((s, e.min(size - 1)))),
        (Ok(s), Err(_)) if b.is_empty() && s < size => Ok(Some((s, size - 1))),
        (Err(_), Ok(n)) if a.is_empty() && n > 0 && size > 0 => {
            Ok(Some((size.saturating_sub(n), size - 1)))
        }
        _ => Err(()),
    }
}

/// A byte source of `size` bytes, whole or the one range asked for, as `serve_file` does a
/// file. `progress` hears how far the response got.
pub fn serve_source(
    req: &Request,
    src: shared::bytes::Source,
    size: u64,
    content_type: &str,
    progress: Option<Box<dyn FnMut(u64) + Send>>,
) -> Response {
    let (status, s, e) = match asked_range(req, size) {
        Ok(None) => (200, 0, size.saturating_sub(1)),
        Ok(Some((s, e))) => (206, s, e),
        Err(()) => {
            return Response::text(416, "invalid range")
                .header("Content-Range", &format!("bytes */{size}"))
        }
    };
    let mut headers = vec![
        ("Content-Type".into(), content_type.into()),
        ("Accept-Ranges".into(), "bytes".into()),
    ];
    if status == 206 {
        headers.push(("Content-Range".into(), format!("bytes {s}-{e}/{size}")));
    }
    Response {
        status,
        headers,
        body: Body::Source {
            src,
            start: s,
            len: if size == 0 { 0 } else { e - s + 1 },
            progress,
        },
        _guard: None,
    }
}

/// A file, whole or the one byte range asked for (`Range: bytes=a-b`); HEAD-friendly.
pub fn serve_file(req: &Request, path: &std::path::Path, content_type: &str) -> Response {
    let Ok(file) = File::open(path) else {
        return Response::text(404, "404 page not found");
    };
    let size = match file.metadata() {
        Ok(m) if m.is_file() => m.len(),
        _ => return Response::text(404, "404 page not found"),
    };
    let whole = |file| Response {
        status: 200,
        headers: vec![
            ("Content-Type".into(), content_type.into()),
            ("Accept-Ranges".into(), "bytes".into()),
        ],
        body: Body::File {
            file,
            start: 0,
            len: size,
        },
        _guard: None,
    };
    // Several ranges: the whole file is a fine answer.
    let range = match asked_range(req, size) {
        Ok(None) => return whole(file),
        Ok(r) => r,
        Err(()) => None,
    };
    match range {
        Some((s, e)) => Response {
            status: 206,
            headers: vec![
                ("Content-Type".into(), content_type.into()),
                ("Accept-Ranges".into(), "bytes".into()),
                ("Content-Range".into(), format!("bytes {s}-{e}/{size}")),
            ],
            body: Body::File {
                file,
                start: s,
                len: e - s + 1,
            },
            _guard: None,
        },
        None => {
            Response::text(416, "invalid range").header("Content-Range", &format!("bytes */{size}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_requests() {
        let raw = b"POST /api/v1/a%20b?q=x+y&k=%2F HTTP/1.1\r\nHost: h\r\nContent-Length: 2\r\n\r\n{}GET / HTTP/1.0\r\n\r\n";
        let mut r = std::io::Cursor::new(&raw[..]);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let q = read_request(&mut r, ip).unwrap().unwrap();
        assert_eq!(
            (q.method.as_str(), q.path.as_str()),
            ("POST", "/api/v1/a b")
        );
        assert_eq!(q.query("q"), Some("x y"));
        assert_eq!(q.query("k"), Some("/"));
        assert_eq!(q.header("host"), Some("h"));
        assert_eq!(q.body, b"{}");
        let q = read_request(&mut r, ip).unwrap().unwrap();
        assert_eq!(q.header("connection"), Some("close"));
        assert!(read_request(&mut r, ip).unwrap().is_none());
        for bad in [
            &b"GET\r\n\r\n"[..],
            b"GET x HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nbad\r\n\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
        ] {
            assert!(read_request(&mut std::io::Cursor::new(bad), ip).is_err());
        }
    }
}
