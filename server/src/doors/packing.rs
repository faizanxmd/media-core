//! Making answers small: text goes out compressed, and an app that already has an answer
//! hears only that it is still the same.

use crate::doors::ask::{map, Answer, Ask};
use crate::doors::http::{Body, Request, Response};
use crate::library::{self, Version};
use shared::json::Value;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::{Arc, Mutex};

/// Text smaller than this fits in one packet as it is.
const WORTH_IT: usize = 1200;
/// Little work for most of the gain: the network at home is fast, and the server isn't.
const EFFORT: u8 = 3;

/// The answer as `req` can have it.
pub fn pack(req: &Request, mut r: Response) -> Response {
    let Body::Bytes(body) = &r.body else { return r };
    let has = |name: &str| r.headers.iter().any(|(k, _)| k == name);
    if r.status != 200 {
        return r;
    }
    if let Some((_, tag)) = r.headers.iter().find(|(k, _)| k == "ETag") {
        let known = req.header("if-none-match").unwrap_or("");
        if known.split(',').any(|k| k.trim() == tag) {
            r.status = 304;
            r.body = Body::Bytes(Arc::default());
            return r;
        }
    }
    let is_text = |t: &str| t.starts_with("application/json") || t.starts_with("text/");
    let kind = r.headers.iter().find(|(k, _)| k == "Content-Type");
    let asked = req.header("accept-encoding").unwrap_or("");
    if has("Content-Encoding")
        || body.len() < WORTH_IT
        || !kind.is_some_and(|(_, t)| is_text(t))
        || !takes_gzip(asked)
    {
        return r;
    }
    r.body = Body::Bytes(Arc::new(gzip(body)));
    as_gzip(r)
}

/// Says that the body is compressed.
fn as_gzip(r: Response) -> Response {
    r.header("Content-Encoding", "gzip")
        .header("Vary", "Accept-Encoding")
}

/// An answer worth keeping: ready to go out either way, with its name.
pub struct Ready {
    kind: &'static str,
    plain: Arc<Vec<u8>>,
    small: Arc<Vec<u8>>,
    tag: String,
}

impl Ready {
    pub fn new(kind: &'static str, body: Vec<u8>) -> Ready {
        Ready {
            kind,
            small: Arc::new(gzip(&body)),
            tag: tag(&body),
            plain: Arc::new(body),
        }
    }

    pub fn answer(&self, req: &Request) -> Response {
        let small = takes_gzip(req.header("accept-encoding").unwrap_or(""));
        let body = if small { &self.small } else { &self.plain };
        let r = Response::shared(200, self.kind, body.clone());
        // An app may keep it, and asks each time whether it is still the same.
        let r = r.header("Cache-Control", "private, no-cache");
        let r = r.header("ETag", &self.tag);
        if small {
            as_gzip(r)
        } else {
            r
        }
    }
}

/// Answers made from the library alone, kept until something in it changes.
#[derive(Default)]
pub struct Kept(Mutex<HashMap<String, (Version, Arc<Ready>)>>);

/// Enough for everyone's shelves.
const KEPT: usize = 24;

/// The answer kept under `name` for this viewer, else what `make` makes of the library now.
pub fn from_library(
    ask: &Ask,
    name: &str,
    make: impl FnOnce() -> library::Result<Vec<(&'static str, Value)>>,
) -> Answer {
    let kept = || ask.app.kept.0.lock().unwrap_or_else(|p| p.into_inner());
    let name = format!("{name} {}", ask.profile().unwrap_or_default());
    // Asked first: a change while it is being made shows at the next look.
    let version = ask.app.library.version()?;
    let last = kept().get(&name).filter(|(v, _)| *v == version).cloned();
    if let Some((_, ready)) = last {
        return Ok(ready.answer(ask.req));
    }
    let mut body = map(make()?).to_json().into_bytes();
    body.push(b'\n');
    let ready = Arc::new(Ready::new("application/json", body));
    let mut all = kept();
    if all.len() >= KEPT {
        all.clear();
    }
    all.insert(name, (version, ready.clone()));
    drop(all);
    Ok(ready.answer(ask.req))
}

fn takes_gzip(asked: &str) -> bool {
    asked.split(',').any(|e| {
        let mut words = e.split(';').map(str::trim);
        words.next() == Some("gzip") && words.next() != Some("q=0")
    })
}

/// Names these bytes, so that an app can say it has them.
fn tag(body: &[u8]) -> String {
    let mut h = DefaultHasher::new();
    h.write(body);
    format!("W/\"{:x}\"", h.finish())
}

/// RFC 1952: a header, the deflated bytes, their checksum and length.
fn gzip(body: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    out.extend(miniz_oxide::deflate::compress_to_vec(body, EFFORT));
    out.extend_from_slice(&crc32(body).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let (mut c, mut bit) = (i as u32, 0);
            while bit < 8 {
                c = (c >> 1) ^ if c & 1 == 1 { 0xedb8_8320 } else { 0 };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let step = |c: u32, b: &u8| TABLE[((c ^ u32::from(*b)) & 255) as usize] ^ (c >> 8);
    !bytes.iter().fold(!0, step)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(headers: &[(&str, &str)]) -> Request {
        let own = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
        Request {
            method: "GET".into(),
            path: "/".into(),
            query: vec![],
            headers: headers.iter().map(own).collect(),
            body: vec![],
            peer: "127.0.0.1".parse().unwrap(),
        }
    }

    fn body(r: &Response) -> &[u8] {
        match &r.body {
            Body::Bytes(b) => b,
            _ => panic!("bytes"),
        }
    }

    #[test]
    fn text_is_compressed_for_who_can_read_it() {
        let text = "{\"title\":\"Lantern Bay\"}".repeat(200).into_bytes();
        let answer = || Response::new(200, "application/json", text.clone());
        let packed = pack(&asked(&[("accept-encoding", "br, gzip;q=0.8")]), answer());
        let z = body(&packed);
        assert!(z.len() < text.len() / 10);
        let inner = &z[10..z.len() - 8];
        assert_eq!(
            miniz_oxide::inflate::decompress_to_vec(inner).unwrap(),
            text
        );
        assert_eq!(z[z.len() - 8..z.len() - 4], crc32(&text).to_le_bytes());
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        for no in [&[][..], &[("accept-encoding", "gzip;q=0")]] {
            assert_eq!(body(&pack(&asked(no), answer())), text);
        }
        let picture = Response::new(200, "image/png", text.clone());
        let same = pack(&asked(&[("accept-encoding", "gzip")]), picture);
        assert_eq!(body(&same), text);
    }

    #[test]
    fn what_an_app_already_has_is_not_sent_again() {
        let answer =
            || Response::new(200, "application/json", b"{}".to_vec()).header("ETag", &tag(b"{}"));
        let has = |t: &str| pack(&asked(&[("if-none-match", t)]), answer());
        let same = has(&tag(b"{}"));
        assert_eq!((same.status, same.len()), (304, 0));
        assert_eq!(has(&tag(b"[]")).status, 200);
    }
}
