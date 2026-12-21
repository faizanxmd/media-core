//! `core://`: packets straight from a Media Core streaming server.
//!
//! Over HTTP the player fetches a file's bytes and demuxes them itself. Over `core-stream` the
//! server demuxes, and sends only the packets of the tracks the player plays, already in
//! order and stamped with the seek they belong to (`proto`). A seek is one message on the
//! open connection instead of new range requests, and the client (`client`) is a `Demuxer`
//! like any container, so the engine above it doesn't change.
//!
//! `core://host:port/Movies/A Film (2024)/A Film (2024).mkv` names a file under the
//! server's library root (percent-escapes allowed). The `Authorization` header in
//! `HttpOptions::headers` is sent as the key.

mod client;
pub mod proto;

pub use client::{CoreStreamDemuxer, CoreStreamSource};

use crate::container::{self, Demuxer};
use crate::error::Result;
use crate::io::{self, HttpOptions, Source};
use std::net::TcpStream;
use std::sync::Arc;

pub const SCHEME: &str = "core://";

/// Whether `uri` names a file on a streaming server.
pub fn is_stream(uri: &str) -> bool {
    uri.get(..SCHEME.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(SCHEME))
}

/// Opens any address the player takes, a file, `http://` or `core://`: the demuxer, and
/// the source behind it (for network stats, interrupting and cancelling).
pub fn open(uri: &str, opts: HttpOptions) -> Result<(Source, Box<dyn Demuxer>)> {
    if is_stream(uri) {
        let d = CoreStreamDemuxer::open(uri, opts)?;
        let src: Source = d.source();
        Ok((src, Box::new(d)))
    } else {
        let src = io::open(uri, opts)?;
        let d = container::open(src.clone())?;
        Ok((src, d))
    }
}

/// `core://host[:port]/path` → (`host:port`, `path` unescaped, without the leading `/`).
pub fn parse_uri(uri: &str) -> Result<(String, String)> {
    let bad = || crate::Error::malformed(format!("not a core:// address: {uri}"));
    if !is_stream(uri) {
        return Err(bad());
    }
    let rest = &uri[SCHEME.len()..];
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() {
        return Err(bad());
    }
    // A bare host, or an IPv6 address in brackets without a port, gets the default port.
    let has_port = match host.rfind(']') {
        Some(end) => host[end..].contains(':'),
        None => host.contains(':'),
    };
    let host = if has_port {
        host.to_string()
    } else {
        format!("{host}:{}", proto::DEFAULT_PORT)
    };
    Ok((host, unescape(path).ok_or_else(bad)?))
}

/// Undoes `%XX` escapes; None when they don't make UTF-8.
fn unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let Some(v) = hex {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Enables TCP keepalive on a `core://` stream socket (60 s idle, 15 s interval, 4 probes).
/// Keeps home-router/NAT state alive across long pauses and detects dead peers in ~2 minutes
/// instead of letting paused clients hang or leak server playback guards forever. Best-effort.
pub fn set_keepalive(sock: &TcpStream) {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;

        #[cfg(any(target_os = "linux", target_os = "android"))]
        const SOL_SOCKET: i32 = 1;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const SO_KEEPALIVE: i32 = 9;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const TCP_KEEPIDLE: i32 = 4;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const TCP_KEEPINTVL: i32 = 5;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const TCP_KEEPCNT: i32 = 6;

        #[cfg(target_os = "macos")]
        const SOL_SOCKET: i32 = 0xffff;
        #[cfg(target_os = "macos")]
        const SO_KEEPALIVE: i32 = 0x0008;
        #[cfg(target_os = "macos")]
        const TCP_KEEPIDLE: i32 = 0x10;
        #[cfg(target_os = "macos")]
        const TCP_KEEPINTVL: i32 = 0x101;
        #[cfg(target_os = "macos")]
        const TCP_KEEPCNT: i32 = 0x102;

        const IPPROTO_TCP: i32 = 6;

        extern "C" {
            fn setsockopt(
                fd: i32,
                level: i32,
                name: i32,
                value: *const std::ffi::c_void,
                len: u32,
            ) -> i32;
        }

        let fd = sock.as_raw_fd();
        let set = |level: i32, opt: i32, val: i32| {
            // SAFETY: `fd` is a valid open socket and `val` is a valid 4-byte `c_int`.
            unsafe {
                setsockopt(
                    fd,
                    level,
                    opt,
                    (&val as *const i32).cast(),
                    std::mem::size_of::<i32>() as u32,
                );
            }
        };
        set(SOL_SOCKET, SO_KEEPALIVE, 1);
        set(IPPROTO_TCP, TCP_KEEPIDLE, 60);
        set(IPPROTO_TCP, TCP_KEEPINTVL, 15);
        set(IPPROTO_TCP, TCP_KEEPCNT, 4);
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let _ = sock;
}

/// The source handle as the engine keeps it.
impl CoreStreamDemuxer {
    pub fn source(&self) -> Source {
        self.handle().clone() as Arc<dyn io::ByteSource>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_keepalive_enables_so_keepalive() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        set_keepalive(&client);
        set_keepalive(&server);

        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        {
            use std::os::fd::AsRawFd;
            #[cfg(any(target_os = "linux", target_os = "android"))]
            const SOL_SOCKET: i32 = 1;
            #[cfg(any(target_os = "linux", target_os = "android"))]
            const SO_KEEPALIVE: i32 = 9;
            #[cfg(target_os = "macos")]
            const SOL_SOCKET: i32 = 0xffff;
            #[cfg(target_os = "macos")]
            const SO_KEEPALIVE: i32 = 0x0008;

            extern "C" {
                fn getsockopt(
                    fd: i32,
                    level: i32,
                    name: i32,
                    value: *mut std::ffi::c_void,
                    len: *mut u32,
                ) -> i32;
            }
            for s in [&client, &server] {
                let mut val: i32 = 0;
                let mut len: u32 = std::mem::size_of::<i32>() as u32;
                // SAFETY: `s` is a valid open socket and `val`/`len` are valid buffers.
                let rc = unsafe {
                    getsockopt(
                        s.as_raw_fd(),
                        SOL_SOCKET,
                        SO_KEEPALIVE,
                        (&mut val as *mut i32).cast(),
                        &mut len,
                    )
                };
                assert_eq!(rc, 0);
                assert_ne!(val, 0, "SO_KEEPALIVE not enabled");
            }
        }
    }

    #[test]
    fn parses_addresses() {
        assert_eq!(
            parse_uri("core://10.0.0.2:9000/Movies/A%20Film%20(2024)/f.mkv").unwrap(),
            ("10.0.0.2:9000".into(), "Movies/A Film (2024)/f.mkv".into())
        );
        assert_eq!(
            parse_uri("CORE://media.local/x.mkv").unwrap(),
            (
                format!("media.local:{}", proto::DEFAULT_PORT),
                "x.mkv".into()
            )
        );
        assert_eq!(
            parse_uri("core://[::1]/a%25b").unwrap().0,
            format!("[::1]:{}", proto::DEFAULT_PORT)
        );
        assert_eq!(parse_uri("core://[::1]:5/a").unwrap().0, "[::1]:5");
        assert_eq!(parse_uri("core://h:1/a%25b").unwrap().1, "a%b");
        assert!(parse_uri("core:///x").is_err());
        assert!(parse_uri("http://h/x").is_err());
        assert!(parse_uri("core://h/%ff").is_err());
        // A stray % is kept as it is.
        assert_eq!(parse_uri("core://h:1/100%").unwrap().1, "100%");
        assert!(is_stream("core://h/x") && !is_stream("mcs"));
    }
}
