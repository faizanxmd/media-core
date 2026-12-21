//! Shared outbound HTTP/HTTPS helpers for TMDB, TorBox, release probing, and update checks.
//!
//! Zero external HTTP crates: `http://` (used by local tests) runs directly over `TcpStream`,
//! and `https://` shells out to `curl --config -` (passing URL, headers, and secrets via stdin
//! so they never appear in process arguments).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::time::Duration;

pub(crate) fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7F)
}

pub(crate) fn escape_curl(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub(crate) fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Lightweight HTTP/HTTPS GET returning response bytes.
pub(crate) fn fetch_bytes(url: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    if has_control_char(url) || bearer.is_some_and(has_control_char) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "control character in URL or header",
        ));
    }
    if let Some(rest) = url.strip_prefix("http://") {
        fetch_http(rest, bearer)
    } else if url.starts_with("https://") {
        fetch_https_curl(url, bearer)
    } else {
        Err(std::io::Error::other("unsupported URL scheme"))
    }
}

fn fetch_https_curl(url: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    let mut cfg = format!("url = \"{}\"\n", escape_curl(url));
    if let Some(tok) = bearer {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl(tok)
        ));
    }
    let mut child = Command::new("curl")
        .args(["-fsSL", "--max-time", "20", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(std::io::Error::other("curl request failed"));
    }
    Ok(out.stdout)
}

fn fetch_http(rest: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    const MAX_RESP: usize = 16 << 20;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr_str = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    };
    let sock_addr = addr_str
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("cannot resolve host"))?;
    let mut sock = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(5))?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    sock.set_write_timeout(Some(Duration::from_secs(10)))?;

    let mut req = format!("GET {path} HTTP/1.0\r\nHost: {hostport}\r\nConnection: close\r\n");
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes())?;

    let mut reader = BufReader::new(sock);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) {
        return Err(std::io::Error::other(format!("HTTP {code}")));
    }
    let mut content_len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().ok();
            }
        }
    }
    let mut body = Vec::new();
    match content_len {
        Some(n) if n <= MAX_RESP => {
            body.resize(n, 0);
            reader.read_exact(&mut body)?;
        }
        Some(_) => return Err(std::io::Error::other("response too large")),
        None => {
            reader.take(MAX_RESP as u64).read_to_end(&mut body)?;
        }
    }
    Ok(body)
}

/// Full curl request supporting custom methods, bearer auth, multipart form fields, and JSON body.
pub(crate) fn curl_request(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    form: Option<&[(String, String)]>,
    json_body: Option<&str>,
    timeout_secs: &str,
) -> Result<Vec<u8>, String> {
    if has_control_char(url) || bearer.is_some_and(has_control_char) {
        return Err("control character in request".into());
    }
    let mut cfg = format!("url = \"{}\"\n", escape_curl(url));
    cfg.push_str(&format!("request = \"{method}\"\n"));
    if let Some(tok) = bearer {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl(tok)
        ));
    }
    if let Some(fields) = form {
        for (k, v) in fields {
            if has_control_char(k) || has_control_char(v) {
                return Err("control character in form field".into());
            }
            cfg.push_str(&format!(
                "form-string = \"{}={}\"\n",
                escape_curl(k),
                escape_curl(v)
            ));
        }
    }
    if let Some(body) = json_body {
        cfg.push_str("header = \"Content-Type: application/json\"\n");
        cfg.push_str(&format!("data-raw = \"{}\"\n", escape_curl(body)));
    }
    let mut child = Command::new("curl")
        .args(["-sSL", "--max-time", timeout_secs, "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "HTTP request failed".into()
        } else {
            format!("HTTP request failed: {err}")
        });
    }
    Ok(out.stdout)
}
