//! aria2c JSON-RPC client.
//! Talks to a running `aria2c` daemon (e.g. `http://127.0.0.1:6800/jsonrpc`) for
//! multi-connection HTTP and torrent/magnet downloads.

use crate::fetch;
use crate::json::JsonExt;
use crate::json::{self, Value};
use std::path::{Path, PathBuf};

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
        let v = self.call("addUri", vec![Value::Array(vec![Value::from(uri)]), opts])?;
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| "aria2 addUri returned non-string gid".to_string())
    }

    pub fn tell_status(&self, gid: &str) -> Result<AriaStatus, String> {
        let keys = Value::Array(STATUS_KEYS.iter().copied().map(Value::from).collect());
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
        if !self.secret.is_empty() {
            params.insert(0, Value::from(format!("token:{}", self.secret)));
        }
        let req = crate::jobj! {"jsonrpc"=>"2.0","id"=>"mc","method"=>format!("aria2.{method}"),"params"=>params};
        let rest = self
            .endpoint
            .strip_prefix("http://")
            .ok_or("aria2 endpoint must be http://")?;
        let mut url = self.endpoint.clone();
        if !rest.contains('/') {
            url.push_str("/jsonrpc");
        }
        let request = fetch::local()
            .post(url)
            .header("Content-Type", "application/json")
            .body(req.to_json());
        let response = fetch::send(request).map_err(|e| e.to_string())?;
        let status = response.status();
        if !status.is_success() && !matches!(status.as_u16(), 400 | 500) {
            return Err(format!("aria2 HTTP {status}"));
        }
        let raw = fetch::bytes(response, 8 << 20).map_err(|e| e.to_string())?;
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

/// Checks whether a command exists on `PATH` (for `/api/tools`).
pub fn tool_installed(cmd: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(cmd).is_file())
}
