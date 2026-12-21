//! Checks a download link before anything is queued: what the server says about the file
//! (name, size, whether it resumes) and, from the first few megabytes, what is inside it
//! (picture, sound, subtitles, length). Nothing is written to disk.
//!
//! Bytes come through the shared HTTP client (TLS, redirects), one ranged request per block, so a probe of a
//! Matroska or MP4 file costs a handful of small requests.

use crate::ingest::url_name;
use crate::json::JsonExt;
use crate::json::Value;
use crate::mediainfo;
use crate::names::guess_release;
use coreplayer::container;
use coreplayer::io::ByteSource;
use coreplayer::{Error as CpError, Result as CpResult};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes fetched per request.
const BLOCK: u64 = 1 << 20;
/// Most requests one probe makes, and how long it may take overall.
const MAX_FETCHES: usize = 16;
const DEADLINE: Duration = Duration::from_secs(30);

/// What the server answered to the first request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Head {
    pub status: u16,
    /// The whole file's size, when the server says.
    pub size: Option<u64>,
    /// The server sent just the bytes asked for (`206`) or says it takes ranges, so a
    /// download can resume.
    pub ranges: bool,
    pub name: String,
    pub content_type: String,
    /// The link after redirects.
    pub url: String,
}

use crate::fetch::{self, has_control_char};

/// Checks `url`: an `http(s)://` link is fetched in part; a magnet only has its name read.
pub fn probe(url: &str) -> Result<Value, (u16, String)> {
    let url = url.trim();
    if has_control_char(url) {
        return Err((400, "Invalid URL".into()));
    }
    if url.starts_with("magnet:?") {
        return Ok(magnet(url));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err((400, "Not a web or magnet link".into()));
    }
    let src = Arc::new(CurlSource::new(url));
    let head = src
        .head()
        .map_err(|e| (502, format!("Couldn't reach the link: {e}")))?;
    if head.status >= 400 {
        return Err((
            502,
            format!("The link answered {} {}", head.status, reason(head.status)),
        ));
    }
    if head.content_type.starts_with("text/html") {
        return Err((
            422,
            "The link opens a web page, not a file. Copy the direct download link.".into(),
        ));
    }
    let name = if head.name.is_empty() {
        url_name(url)
    } else {
        head.name.clone()
    };

    let mut out = crate::jobj! {
        "url" => url,
        "name" => name.as_str(),
    };
    out.push_some("size", head.size.map(|s| s as i64));
    out.push("resumes", head.ranges);
    out.push_nonempty("type", &head.content_type);
    out.push_some(
        "expires",
        short_lived(url).or_else(|| short_lived(&head.url)),
    );
    let lower = name.to_ascii_lowercase();
    let is_archive = [".zip", ".rar", ".7z"].iter().any(|e| lower.ends_with(e));
    if is_archive {
        out.push("archive", true);
    }
    out.push("guess", guess_json(&name));

    // What's inside: only worth the requests when the file is a video we can read.
    if !is_archive {
        let path = Path::new(&name);
        match container::open(src.clone()) {
            Ok(demux) => {
                let mut info = mediainfo::from_media_info(
                    demux.info(),
                    path,
                    head.size.map_or(0, |s| s as i64),
                );
                info.remove("chapters");
                out.push("media", info);
            }
            Err(e) => out.push("media_error", short_err(&e)),
        }
    }
    out.push("fetched", src.fetched() as i64);
    Ok(out)
}

fn magnet(url: &str) -> Value {
    let name = url
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("dn="))
        .map(pct_decode)
        .unwrap_or_default();
    crate::jobj! {
        "url" => url,
        "magnet" => true,
        "name" => name.as_str(),
        "guess" => guess_json(&name),
    }
}

fn guess_json(name: &str) -> Value {
    let g = guess_release(name);
    let mut o = crate::jobj! {
        "kind" => if g.show { "show" } else { "movie" },
        "title" => g.title.as_str(),
    };
    if g.year > 0 {
        o.push("year", g.year as i64);
    }
    if g.season > 0 {
        o.push("season", g.season as i64);
    }
    if g.episode > 0 {
        o.push("episode", g.episode as i64);
    }
    o
}

fn short_err(e: &CpError) -> String {
    match e {
        CpError::Unsupported(_) => "Not a video this check can read".into(),
        CpError::Http(m) if m.contains("range") => {
            "The server won't send parts of the file, so the details aren't known until it downloads".into()
        }
        _ => "Couldn't read the details from the start of the file".into(),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        401 | 403 => "(not allowed: the link may have expired)",
        404 | 410 => "(not found: the link may have expired)",
        429 => "(too many requests: try again shortly)",
        _ => "",
    }
}

/// Why a link looks like it stops working soon, if it does.
pub fn short_lived(url: &str) -> Option<&'static str> {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or("")
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.ends_with(".workers.dev") {
        return Some("Proxy link (workers.dev): these often stop working");
    }
    if host.ends_with("googleusercontent.com") {
        return Some("Google download link: it stops working after a while");
    }
    let query = url
        .split_once('?')
        .map_or("", |(_, q)| q)
        .to_ascii_lowercase();
    let signed = query.split('&').any(|kv| {
        let k = kv.split('=').next().unwrap_or("");
        matches!(
            k,
            "expires"
                | "expire"
                | "exp"
                | "x-amz-expires"
                | "x-amz-signature"
                | "signature"
                | "sig"
                | "token"
                | "e"
        )
    });
    signed.then_some("Signed link: it stops working after a while")
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file name in a `Content-Disposition` header (`filename*=UTF-8''…` wins).
pub fn disposition_name(v: &str) -> String {
    let mut plain = String::new();
    for part in v.split(';') {
        let part = part.trim();
        if let Some(x) = part.strip_prefix("filename*=") {
            let x = x.trim_matches('"');
            let x = x.split_once("''").map_or(x, |(_, n)| n);
            return clean_name(&pct_decode(x));
        }
        if let Some(x) = part.strip_prefix("filename=") {
            plain = x.trim_matches('"').to_string();
        }
    }
    clean_name(&plain)
}

fn clean_name(n: &str) -> String {
    n.rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// A link read in blocks through the shared HTTP client, kept in memory for the probe's few reads.
struct CurlSource {
    url: String,
    started: Instant,
    st: Mutex<State>,
}

#[derive(Default)]
struct State {
    head: Option<Head>,
    blocks: HashMap<u64, Arc<Vec<u8>>>,
    fetches: usize,
    bytes: u64,
}

impl CurlSource {
    fn new(url: &str) -> CurlSource {
        CurlSource {
            url: url.to_string(),
            started: Instant::now(),
            st: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn head(&self) -> CpResult<Head> {
        self.block(0)?;
        Ok(self.lock().head.clone().unwrap_or_default())
    }

    fn fetched(&self) -> u64 {
        self.lock().bytes
    }

    fn block(&self, n: u64) -> CpResult<Arc<Vec<u8>>> {
        if let Some(b) = self.lock().blocks.get(&n) {
            return Ok(b.clone());
        }
        {
            let st = self.lock();
            if st.fetches >= MAX_FETCHES || self.started.elapsed() > DEADLINE {
                return Err(CpError::Http("probe budget spent".into()));
            }
            if n > 0 && st.head.as_ref().is_some_and(|h| !h.ranges) {
                return Err(CpError::Http("no range support".into()));
            }
        }
        let (head, body) = fetch(&self.url, n * BLOCK, BLOCK)?;
        if n > 0 && head.status != 206 {
            // A whole-file answer starts at byte 0, not at this block.
            return Err(CpError::Http("no range support this time".into()));
        }
        let body = Arc::new(body);
        let mut st = self.lock();
        st.fetches += 1;
        st.bytes += body.len() as u64;
        if n == 0 || st.head.is_none() {
            st.head = Some(head);
        }
        st.blocks.insert(n, body.clone());
        Ok(body)
    }
}

impl ByteSource for CurlSource {
    fn len(&self) -> Option<u64> {
        self.lock().head.as_ref().and_then(|h| h.size)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> CpResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.len().is_some_and(|l| offset >= l) {
            return Ok(0);
        }
        let n = offset / BLOCK;
        let b = self.block(n)?;
        let at = (offset - n * BLOCK) as usize;
        if at >= b.len() {
            return Ok(0);
        }
        let k = buf.len().min(b.len() - at);
        buf[..k].copy_from_slice(&b[at..at + k]);
        Ok(k)
    }
}

/// One ranged GET: the final response's headers and at most `len` bytes of body. A server
/// that ignores the range is cut off after `len` bytes instead of sending the whole file.
fn fetch(url: &str, from: u64, len: u64) -> CpResult<(Head, Vec<u8>)> {
    let req = fetch::request(reqwest::Method::GET, url, None)
        .map_err(|e| CpError::Http(e.to_string()))?
        .header("Range", format!("bytes={from}-{}", from + len - 1))
        .header("Accept-Encoding", "identity")
        .header("User-Agent", "Mozilla/5.0 (X11; Linux x86_64) media-core");
    let response = fetch::send(req).map_err(|e| CpError::Http(e.to_string()))?;
    let status = response.status().as_u16();
    let header = |key: &str| {
        response
            .headers()
            .get(key)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let url = response.url().to_string();
    let mut name = disposition_name(header("content-disposition"));
    if name.is_empty() {
        name = url_name(&url);
    }
    let head = Head {
        status,
        url,
        name,
        content_type: header("content-type").to_ascii_lowercase(),
        size: if status == 200 {
            header("content-length").parse().ok()
        } else {
            header("content-range")
                .rsplit('/')
                .next()
                .and_then(|n| n.parse().ok())
        },
        ranges: status == 206 || header("accept-ranges").eq_ignore_ascii_case("bytes"),
    };
    let mut body = Vec::new();
    response
        .take(len)
        .read_to_end(&mut body)
        .map_err(|e| CpError::Http(e.to_string()))?;
    Ok((head, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn probe_responses(replies: &[&'static str]) -> (Head, Vec<u8>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/d/1", listener.local_addr().unwrap());
        let replies = replies.to_vec();
        let server = std::thread::spawn(move || {
            for reply in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&sock);
                let mut range = false;
                for line in (&mut reader).lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    range |= line.eq_ignore_ascii_case("Range: bytes=0-3");
                }
                assert!(range);
                sock.write_all(reply.as_bytes()).unwrap();
            }
        });
        let result = fetch(&url, 0, 4).unwrap();
        server.join().unwrap();
        result
    }
    #[test]
    fn reads_the_final_response_after_redirects() {
        let(h,body)=probe_responses(&[
            "HTTP/1.1 302 Found\r\nLocation: /f/Arrival.2016.1080p.mkv?e=1\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4500000000\r\nContent-Type: video/x-matroska\r\nContent-Length: 4\r\n\r\nBODY"]);
        assert_eq!(body, b"BODY");
        assert_eq!(h.status, 206);
        assert!(h.ranges);
        assert_eq!(h.size, Some(4_500_000_000));
        assert_eq!(h.name, "Arrival.2016.1080p.mkv");
        assert_eq!(h.content_type, "video/x-matroska");
    }

    #[test]
    fn a_server_without_ranges_still_gives_its_size() {
        let(h,body)=probe_responses(&["HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nContent-Disposition: attachment; filename=\"Dark S01E01.mkv\"\r\n\r\nabcdef"]);
        assert_eq!(body, b"abcd");
        assert!(!h.ranges);
        assert_eq!(h.size, Some(1234));
        assert_eq!(h.name, "Dark S01E01.mkv");
    }

    #[test]
    fn disposition_prefers_the_encoded_name() {
        assert_eq!(
            disposition_name(
                "attachment; filename=\"a.mkv\"; filename*=UTF-8''Am%C3%A9lie%20(2001).mkv"
            ),
            "Amélie (2001).mkv"
        );
        assert_eq!(disposition_name("inline; filename=../../x.mkv"), "x.mkv");
    }

    #[test]
    fn spots_links_that_expire() {
        assert!(short_lived("https://a.b.workers.dev/f.mkv").is_some());
        assert!(short_lived("https://video-downloads.googleusercontent.com/x").is_some());
        assert!(short_lived("https://cdn.example.com/f.mkv?Expires=1&Signature=x").is_some());
        assert!(short_lived("https://cdn.example.com/f.mkv").is_none());
    }

    #[test]
    fn magnets_give_their_name() {
        let v = probe("magnet:?xt=urn:btih:abc&dn=Dark.S01E02.1080p.WEB.mkv").unwrap();
        assert_eq!(v.s("name"), "Dark.S01E02.1080p.WEB.mkv");
        let g = v.get("guess").unwrap();
        assert_eq!(g.s("kind"), "show");
        assert_eq!(g.n("season"), 1.0);
        assert_eq!(g.n("episode"), 2.0);
    }

    #[test]
    fn rejects_control_chars_in_urls() {
        for bad in [
            "https://example.com/file.mkv\noutput = /tmp/pwn",
            "https://example.com/file.mkv\r\nurl = file:///etc/passwd",
            "http://10.0.0.5/file\x00.mkv",
            "http://10.0.0.5/file\x1f.mkv",
            "http://10.0.0.5/file\x7f.mkv",
        ] {
            let err = probe(bad).unwrap_err();
            assert_eq!(err.0, 400, "{bad:?}");
            assert!(fetch(bad, 0, 1024).is_err(), "{bad:?}");
        }
    }
}
