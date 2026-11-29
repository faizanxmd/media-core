//! A minimal HTTP/1.1 client: one GET with a byte range, its status and headers, and a body
//! to read. That is all a media player needs from the engine, and doing it ourselves means
//! no hidden buffering between the socket and the cache.

use crate::error::{Error, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    /// Path and query, starting with '/'.
    pub path: String,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url> {
        let rest = if let Some(r) = s.strip_prefix("http://") {
            r
        } else if s.starts_with("https://") {
            return Err(Error::unsupported(
                "https (use the platform source for TLS)",
            ));
        } else {
            return Err(Error::unsupported(format!("not an http url: {s}")));
        };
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
                    .unwrap_or(80),
            )
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (
                    h.to_string(),
                    p.parse().map_err(|_| Error::malformed("bad port"))?,
                ),
                None => (hostport.to_string(), 80),
            }
        };
        if host.is_empty() {
            return Err(Error::malformed("empty host"));
        }
        Ok(Url {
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
        if self.port == 80 {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }
}

/// A response whose body is being read from the socket.
pub struct Response {
    /// Offset of the body's first byte in the whole file.
    pub start: u64,
    /// Body length in bytes.
    pub length: u64,
    /// Size of the whole file, from Content-Range (or Content-Length for a 200).
    pub total: Option<u64>,
    body: BufReader<TcpStream>,
    left: u64,
}

impl Response {
    /// Reads body bytes; 0 at the end of the body.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        // Clamped in u64 first: on 32-bit ARM `as usize` would wrap a big remainder.
        let want = self.left.min(buf.len() as u64) as usize;
        let n = self.body.read(&mut buf[..want])?;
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

    /// A handle that can abort this response from another thread.
    pub fn aborter(&self) -> Result<TcpStream> {
        Ok(self.body.get_ref().try_clone()?)
    }
}

impl Url {
    /// Where a `Location` header points, from this URL (absolute, or a path on this host).
    pub fn join(&self, location: &str) -> Result<Url> {
        if location.starts_with("http://") || location.starts_with("https://") {
            Url::parse(location)
        } else if location.starts_with('/') {
            Ok(Url {
                path: location.to_string(),
                ..self.clone()
            })
        } else {
            Err(Error::Http(format!(
                "can't follow redirect to {location:?}"
            )))
        }
    }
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
    /// Sends the request; a redirect is an error here (only opening follows them).
    pub fn send(&self) -> Result<Response> {
        match self.exchange()? {
            Reply::Body(r) => Ok(r),
            Reply::Moved(to) => Err(Error::Http(format!("moved to {to}"))),
        }
    }

    pub fn exchange(&self) -> Result<Reply> {
        // Every address the name has, in order (an IPv6 one that doesn't answer falls to IPv4).
        let mut sock = Err(Error::Http(format!("no address for {}", self.url.host)));
        for addr in (self.url.host.as_str(), self.url.port).to_socket_addrs()? {
            sock = TcpStream::connect_timeout(&addr, self.connect_timeout).map_err(Error::from);
            if sock.is_ok() {
                break;
            }
        }
        let sock = sock?;
        sock.set_nodelay(true)?;
        sock.set_read_timeout(Some(self.read_timeout))?;
        sock.set_write_timeout(Some(self.connect_timeout))?;

        let range = match self.to {
            Some(to) => format!("bytes={}-{}", self.from, to),
            None => format!("bytes={}-", self.from),
        };
        let mut head = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: {}\r\nAccept-Encoding: identity\r\nUser-Agent: CorePlayer/0.1\r\nConnection: close\r\n",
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
        (&sock).write_all(head.as_bytes())?;

        let mut body = BufReader::with_capacity(256 * 1024, sock);
        let mut line = String::new();
        body.read_line(&mut line)?;
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::Http(format!("bad status line {line:?}")))?;

        let mut length = None;
        let mut content_range = None;
        let mut location = None;
        let mut chunked = false;
        loop {
            line.clear();
            if body.read_line(&mut line)? == 0 {
                return Err(Error::Http("headers ended early".into()));
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let Some((k, v)) = l.split_once(':') else {
                continue;
            };
            let v = v.trim();
            match k.to_ascii_lowercase().as_str() {
                "content-length" => length = v.parse::<u64>().ok(),
                "content-range" => content_range = parse_content_range(v),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                "location" => location = Some(v.to_string()),
                _ => {}
            }
        }

        match status {
            206 => {}
            200 if self.from == 0 => {}
            200 => return Err(Error::Http("server ignores byte ranges".into())),
            416 => return Err(Error::Eof),
            301 | 302 | 303 | 307 | 308 => {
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
        if chunked {
            return Err(Error::Http("chunked body on a media file".into()));
        }
        let length = length.ok_or_else(|| Error::Http("no Content-Length".into()))?;
        let (start, total) = match (status, content_range) {
            (206, Some((s, _, t))) => (s, t),
            (206, None) => return Err(Error::Http("206 without Content-Range".into())),
            _ => (0, Some(length)),
        };
        Ok(Reply::Body(Response {
            start,
            length,
            total,
            body,
            left: length,
        }))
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

/// Aborts a blocked read on another thread.
pub fn abort(sock: &TcpStream) {
    let _ = sock.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(Url::parse("https://x").is_err());
    }

    #[test]
    fn joins_redirects() {
        let u = Url::parse("http://10.0.0.5:8780/a/b?x=1").unwrap();
        assert_eq!(u.join("/c").unwrap().path, "/c");
        assert_eq!(u.join("/c").unwrap().port, 8780);
        assert_eq!(u.join("http://10.0.0.6/d").unwrap().host, "10.0.0.6");
        assert!(u.join("e").is_err());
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
