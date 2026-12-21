//! Minimal `aria2c` JSON-RPC 2.0 client over stdlib `TcpStream` (no HTTP crate needed).
//! Talks to a running `aria2c` daemon (e.g. `http://127.0.0.1:6800/jsonrpc`) for
//! multi-connection HTTP and torrent/magnet downloads.

use crate::json::{self, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

const STATUS_KEYS: &[&str] = &[
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "downloadSpeed",
    "errorMessage",
    "files",
];

#[derive(Clone, Debug)]
pub struct Aria2 {
    endpoint: String,
    secret: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AriaStatus {
    pub gid: String,
    pub status: String,
    pub total_bytes: u64,
    pub completed_bytes: u64,
    pub speed_bps: u64,
    pub error_message: String,
    pub files: Vec<PathBuf>,
}

impl Aria2 {
    pub fn new(endpoint: impl Into<String>, secret: impl Into<String>) -> Aria2 {
        Aria2 {
            endpoint: endpoint.into(),
            secret: secret.into(),
        }
    }

    /// Reads `rpc-secret` and `rpc-listen-port` from an `aria2.conf` file if present.
    pub fn from_conf(path: &Path) -> Option<Aria2> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut port = "6800".to_string();
        let mut secret = String::new();
        for line in text.lines() {
            let line = line.trim();
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "rpc-secret" => secret = v.trim().to_string(),
                    "rpc-listen-port" => port = v.trim().to_string(),
                    _ => {}
                }
            }
        }
        Some(Aria2::new(
            format!("http://127.0.0.1:{port}/jsonrpc"),
            secret,
        ))
    }

    pub fn version(&self) -> Result<String, String> {
        let v = self.call("getVersion", vec![])?;
        Ok(v.s("version").to_string())
    }

    pub fn add_uri(&self, uri: &str, dir: &Path, out: Option<&str>) -> Result<String, String> {
        self.submit(uri, dir, out, None)
    }

    pub(crate) fn submit(
        &self,
        uri: &str,
        dir: &Path,
        out: Option<&str>,
        gid: Option<&str>,
    ) -> Result<String, String> {
        let mut opts = Value::obj();
        if let Some(gid) = gid {
            opts.push("gid", gid);
        }
        opts.push("dir", dir.to_string_lossy().as_ref());
        if let Some(name) = out.filter(|s| !s.is_empty()) {
            opts.push("out", name);
        }
        let v = self.call("addUri", vec![Value::Arr(vec![Value::from(uri)]), opts])?;
        v.str()
            .map(str::to_string)
            .ok_or_else(|| "aria2 addUri returned non-string gid".to_string())
    }

    pub fn tell_status(&self, gid: &str) -> Result<AriaStatus, String> {
        let keys = Value::Arr(STATUS_KEYS.iter().copied().map(Value::from).collect());
        let v = self.call("tellStatus", vec![Value::from(gid), keys])?;
        Ok(parse_status(&v))
    }

    pub fn pause(&self, gid: &str) -> Result<(), String> {
        self.call("forcePause", vec![Value::from(gid)]).map(|_| ())
    }

    pub fn unpause(&self, gid: &str) -> Result<(), String> {
        self.call("unpause", vec![Value::from(gid)]).map(|_| ())
    }

    pub fn remove(&self, gid: &str) -> Result<(), String> {
        self.call("forceRemove", vec![Value::from(gid)]).map(|_| ())
    }

    pub fn forget_result(&self, gid: &str) -> Result<(), String> {
        self.call("removeDownloadResult", vec![Value::from(gid)])
            .map(|_| ())
    }

    fn call(&self, method: &str, mut params: Vec<Value>) -> Result<Value, String> {
        let mut all_params = Vec::with_capacity(params.len() + 1);
        if !self.secret.is_empty() {
            all_params.push(Value::from(format!("token:{}", self.secret)));
        }
        all_params.append(&mut params);

        let mut req = Value::obj();
        req.push("jsonrpc", "2.0");
        req.push("id", "mc");
        req.push("method", format!("aria2.{method}"));
        req.push("params", Value::Arr(all_params));

        let body = req.to_json();
        let raw = post_json(&self.endpoint, body.as_bytes()).map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&raw).map_err(|_| "invalid utf-8 from aria2".to_string())?;
        let resp = json::parse(text).map_err(|e| format!("bad aria2 json: {e}"))?;
        if let Some(err) = resp.get("error") {
            let msg = err.s("message");
            return Err(if msg.is_empty() {
                "aria2 rpc error".into()
            } else {
                msg.to_string()
            });
        }
        resp.get("result")
            .cloned()
            .ok_or_else(|| "missing result from aria2".to_string())
    }
}

fn parse_status(v: &Value) -> AriaStatus {
    let u64_field = |k: &str| v.s(k).parse::<u64>().unwrap_or(0);
    let files = v
        .get("files")
        .map(Value::arr)
        .unwrap_or_default()
        .iter()
        .map(|f| f.s("path"))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    AriaStatus {
        gid: v.s("gid").to_string(),
        status: v.s("status").to_string(),
        total_bytes: u64_field("totalLength"),
        completed_bytes: u64_field("completedLength"),
        speed_bps: u64_field("downloadSpeed"),
        error_message: v.s("errorMessage").to_string(),
        files,
    }
}

fn post_json(endpoint: &str, body: &[u8]) -> std::io::Result<Vec<u8>> {
    const MAX_RESP: usize = 8 << 20;
    let rest = endpoint
        .strip_prefix("http://")
        .ok_or_else(|| std::io::Error::other("aria2 endpoint must be http://"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/jsonrpc"),
    };
    let addr_str = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    };
    let sock_addr = addr_str
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("cannot resolve aria2 host"))?;
    let mut sock = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(2))?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    sock.set_write_timeout(Some(Duration::from_secs(5)))?;

    let req = format!(
        "POST {path} HTTP/1.0\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(req.as_bytes())?;
    sock.write_all(body)?;

    let mut reader = BufReader::new(sock);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) && code != 400 && code != 500 {
        return Err(std::io::Error::other(format!("aria2 HTTP {code}")));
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
    let mut out = Vec::new();
    match content_len {
        Some(n) if n <= MAX_RESP => {
            out.resize(n, 0);
            reader.read_exact(&mut out)?;
        }
        Some(_) => return Err(std::io::Error::other("aria2 response too large")),
        None => {
            reader.take(MAX_RESP as u64).read_to_end(&mut out)?;
        }
    }
    Ok(out)
}

/// Checks whether a command exists on `PATH` (for `/api/tools`).
pub fn tool_installed(cmd: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(cmd).is_file())
}
