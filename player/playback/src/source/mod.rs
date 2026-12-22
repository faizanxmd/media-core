//! `core://`: packets straight from a Media Core streaming server.
//!
//! Over HTTP the player fetches a file's bytes and demuxes them itself. Over the Protocol the
//! server demuxes, and sends only the packets of the tracks the player plays, already in
//! order and stamped with the seek they belong to (`shared::protocol`). A seek is one message on the
//! open connection instead of new range requests, and the client (`protocol_client`) is a `Demuxer`
//! like any container, so the player above it doesn't change.
//!
//! `core://host:port/Movies/A Film (2024)/A Film (2024).mkv` names a file under the
//! server's library root (percent-escapes allowed). The `Authorization` header in
//! `HttpOptions::headers` is sent as the key.

mod protocol_client;

pub use protocol_client::{ProtocolDemuxer, ProtocolSource};

use shared::bytes::{HttpOptions, Source};
use shared::container::{self, Demuxer};
use shared::error::Result;
use shared::protocol;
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
        let d = ProtocolDemuxer::open(uri, opts)?;
        let src: Source = d.source();
        Ok((src, Box::new(d)))
    } else {
        let src = streaming::open(uri, opts)?;
        let d = container::open(src.clone())?;
        Ok((src, d))
    }
}

/// `core://host[:port]/path` → (`host:port`, `path` unescaped, without the leading `/`).
pub fn parse_uri(uri: &str) -> Result<(String, String)> {
    let bad = || shared::Error::malformed(format!("not a core:// address: {uri}"));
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
        format!("{host}:{}", protocol::DEFAULT_PORT)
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

/// The source handle as the player keeps it.
impl ProtocolDemuxer {
    pub fn source(&self) -> Source {
        self.handle().clone() as Arc<dyn shared::bytes::ByteSource>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        assert_eq!(
            parse_uri("core://10.0.0.2:9000/Movies/A%20Film%20(2024)/f.mkv").unwrap(),
            ("10.0.0.2:9000".into(), "Movies/A Film (2024)/f.mkv".into())
        );
        assert_eq!(
            parse_uri("CORE://media.local/x.mkv").unwrap(),
            (
                format!("media.local:{}", protocol::DEFAULT_PORT),
                "x.mkv".into()
            )
        );
        assert_eq!(
            parse_uri("core://[::1]/a%25b").unwrap().0,
            format!("[::1]:{}", protocol::DEFAULT_PORT)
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
