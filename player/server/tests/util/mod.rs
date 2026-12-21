//! A throwaway library folder with the player's test clips in it, and a server over it.

use core_engine::{Config, Handle, Server};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/data")
        .join(name)
}

/// Serialises integration tests that spawn `ffmpeg` so `transform`'s child-process check
/// never sees another test's `ffmpeg`.
pub fn ffmpeg_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// A folder under the system's temp dir, removed when dropped.
pub struct Library {
    pub dir: PathBuf,
    pub root: PathBuf,
}

impl Library {
    pub fn new() -> Library {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "core-engine-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let root = dir.join("library");
        std::fs::create_dir_all(&root).unwrap();
        Library { dir, root }
    }

    /// Copies a test clip to `rel` under the root.
    pub fn add(&self, clip: &str, rel: &str) -> &Self {
        let to = self.root.join(rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(data(clip), to).unwrap();
        self
    }

    pub fn serve(&self) -> Handle {
        self.serve_with(|_| {})
    }

    pub fn serve_with(&self, f: impl FnOnce(&mut Config)) -> Handle {
        let mut cfg = Config::new(&self.root);
        f(&mut cfg);
        Server::bind("127.0.0.1:0", cfg).unwrap().spawn()
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub const FILM: &str = "Movies/A Film (2024)/A Film (2024).mkv";

pub type Answer = dyn Fn(&str, &str, &str) -> Option<String> + Send + Sync;

/// A stand-in server: `answer(method, path, body)` gives a 200 body or `None` (404).
/// Every request is recorded as `METHOD path body`.
pub struct Fake {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    pub fn start(answer: Arc<Answer>) -> Fake {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop_bg, seen_bg) = (stop.clone(), seen.clone());
        let worker = std::thread::spawn(move || {
            for mut s in ln.incoming().flatten() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut len = 0usize;
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                    if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).to_string();
                seen_bg
                    .lock()
                    .unwrap()
                    .push(format!("{method} {path} {body}"));
                let (status, out) = match answer(&method, &path, &body) {
                    Some(b) => ("200 OK", b),
                    None => ("404 Not Found", "{}".to_string()),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        Fake {
            addr,
            seen,
            stop,
            worker: Some(worker),
        }
    }

    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Delay the server's bytes to ensure Play interrupts a pending prewarm.
pub struct Proxy(SocketAddr);
impl Proxy {
    pub fn url(&self, srv: &Handle, path: &str) -> String {
        srv.url(path)
            .replace(&srv.addr().to_string(), &self.0.to_string())
    }
}
pub fn slow_link(to: SocketAddr) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut client, _)) = listener.accept() {
            let mut upstream = TcpStream::connect(to).unwrap();
            let mut reader = client.try_clone().unwrap();
            let mut writer = upstream.try_clone().unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut reader, &mut writer);
                let _ = writer.shutdown(Shutdown::Both);
            });
            let mut chunk = [0; 1000];
            while let Ok(n) = upstream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
                if client.write_all(&chunk[..n]).is_err() {
                    break;
                }
            }
            let _ = client.shutdown(Shutdown::Both);
        }
    });
    Proxy(addr)
}

/// Writes `bytes` to `rel` under `root`, making its folders.
pub fn touch(root: &Path, rel: &str, bytes: &[u8]) {
    let to = root.join(rel);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::write(to, bytes).unwrap();
}

/// An HTTP response, read whole.
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> core_engine::json::Value {
        let s = std::str::from_utf8(&self.body).unwrap();
        core_engine::json::parse(s).unwrap_or_else(|e| panic!("{e}: {s}"))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One request on a connection of its own.
pub fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a full response head");
    let head = std::str::from_utf8(&raw[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.trim().to_string(), v.trim().to_string())
        })
        .collect();
    let body = raw[end + 4..].to_vec();
    let r = Resp {
        status,
        headers,
        body,
    };
    if method != "HEAD" {
        let n: usize = r.header("content-length").unwrap().parse().unwrap();
        assert_eq!(n, r.body.len(), "Content-Length");
    }
    r
}

pub fn get(addr: SocketAddr, path: &str, key: Option<&str>) -> Resp {
    let auth = key.map(|k| format!("Bearer {k}"));
    let h: Vec<(&str, &str)> = auth.iter().map(|a| ("Authorization", a.as_str())).collect();
    request(addr, "GET", path, &h, b"")
}

pub fn post_json(addr: SocketAddr, path: &str, key: Option<&str>, body: &str) -> Resp {
    let auth = key.map(|k| format!("Bearer {k}"));
    let mut h: Vec<(&str, &str)> = auth.iter().map(|a| ("Authorization", a.as_str())).collect();
    h.push(("Content-Type", "application/json"));
    request(addr, "POST", path, &h, body.as_bytes())
}

/// The apps' API in front of `core`, on a port of its own.
pub fn serve_http(core: &Handle) -> core_engine::http::HttpHandle {
    core_engine::http::Http::bind("127.0.0.1:0", core.clone())
        .unwrap()
        .spawn()
}

/// A made-up device key, and `devices.json` holding its hash, in `state`.
pub fn pair_device(state: &Path, key: &str, kind: &str) {
    let hash = core_engine::auth::hash_token(key);
    let body = format!(
        r#"{{"v":1,"devices":[{{"id":"d_test1","name":"Living room TV","kind":"{kind}","role":"player","hash":"{hash}","created":1,"seen":1}}]}}"#
    );
    touch(state, "devices.json", body.as_bytes());
}
