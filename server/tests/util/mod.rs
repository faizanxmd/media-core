//! A throwaway library folder with the player's test clips in it, and a server over it.
#![allow(dead_code)]

use server::{Config, Handle, Server};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

pub fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../shared/tests/data")
        .join(name)
}

static FFMPEG: RwLock<()> = RwLock::new(());

/// For a test that starts `ffmpeg`: others may as well, but not one that counts them.
pub fn uses_ffmpeg() -> RwLockReadGuard<'static, ()> {
    FFMPEG.read().unwrap_or_else(|p| p.into_inner())
}

/// For a test that checks that every `ffmpeg` is gone: no other starts one meanwhile.
pub fn counts_ffmpeg() -> RwLockWriteGuard<'static, ()> {
    FFMPEG.write().unwrap_or_else(|p| p.into_inner())
}

/// Stops a server when the test (its thread) ends. Otherwise all of them run until the last test
/// is done, hundreds of threads together.
fn stop_after(stop: impl Fn() + 'static) {
    struct Running(Vec<Box<dyn Fn()>>);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.iter().for_each(|stop| stop());
        }
    }
    thread_local!(static RUNNING: RefCell<Running> = const { RefCell::new(Running(Vec::new())) });
    RUNNING.with_borrow_mut(|r| r.0.push(Box::new(stop)));
}

/// A server on a port of its own, until the test ends.
pub fn start_server(cfg: Config) -> Handle {
    let core = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let running = core.clone();
    stop_after(move || running.shutdown());
    core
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
        start_server(cfg)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub const FILM: &str = "Movies/A Film (2024)/A Film (2024).mkv";

/// How the proxy treats one connection: the server's bytes wait `delay` before they start
/// coming, and stop (the connection cut) after `cut` of them; with `trickle`, at most so many
/// bytes go each so often (a slow link).
#[derive(Clone, Copy, Debug, Default)]
pub struct Leg {
    pub delay: Duration,
    pub cut: Option<usize>,
    pub trickle: Option<(usize, Duration)>,
}

/// A TCP proxy in front of a server, slow or broken on purpose.
pub struct Proxy {
    pub addr: SocketAddr,
    pub connections: Arc<AtomicUsize>,
}

impl Proxy {
    /// `url` (the server's) through the proxy instead.
    pub fn url(&self, srv: &Handle, path: &str) -> String {
        srv.url(path)
            .replace(&srv.addr().to_string(), &self.addr.to_string())
    }
}

/// Proxies to `to`, the `n`th connection as `leg(n)` says.
pub fn proxy(to: SocketAddr, leg: impl Fn(usize) -> Leg + Send + 'static) -> Proxy {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let n = count.fetch_add(1, Ordering::SeqCst);
            let Ok(up) = TcpStream::connect(to) else {
                continue;
            };
            let how = leg(n);
            let (c2, up2) = (c.try_clone().unwrap(), up.try_clone().unwrap());
            // Player to server, as it comes; either end closing closes both.
            std::thread::spawn(move || {
                pipe(c2, up2, Leg::default());
            });
            std::thread::spawn(move || pipe(up, c, how));
        }
    });
    Proxy { addr, connections }
}

fn pipe(mut from: TcpStream, mut to: TcpStream, how: Leg) {
    let mut buf = vec![0u8; 64 << 10];
    let mut moved = 0usize;
    let mut first = true;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if std::mem::take(&mut first) && !how.delay.is_zero() {
            std::thread::sleep(how.delay);
        }
        let n = match how.cut {
            Some(c) => n.min(c - moved),
            None => n,
        };
        let sent = match how.trickle {
            Some((step, every)) => buf[..n].chunks(step.max(1)).all(|c| {
                std::thread::sleep(every);
                to.write_all(c).is_ok()
            }),
            None => to.write_all(&buf[..n]).is_ok(),
        };
        if !sent {
            break;
        }
        moved += n;
        if how.cut.is_some_and(|c| moved >= c) {
            break;
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

/// Threads of this process whose name starts with `prefix` (Linux; 0 elsewhere).
pub fn threads_named(prefix: &str) -> usize {
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    dir.flatten()
        .filter(|t| {
            std::fs::read_to_string(t.path().join("comm"))
                .is_ok_and(|c| c.trim_end().starts_with(prefix))
        })
        .count()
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

    pub fn json(&self) -> shared::json::Value {
        let s = std::str::from_utf8(&self.body).unwrap();
        shared::json::parse(s).unwrap_or_else(|e| panic!("{e}: {s}"))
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
pub fn serve_http(core: &Handle) -> server::doors::http::HttpHandle {
    let http = server::doors::http::Http::bind("127.0.0.1:0", core.clone())
        .unwrap()
        .spawn();
    let running = http.clone();
    stop_after(move || running.shutdown());
    http
}

/// A made-up device key, and `devices.json` holding its hash, in `state`.
pub fn pair_device(state: &Path, key: &str, kind: &str) {
    let hash = server::doors::auth::hash_token(key);
    let body = format!(
        r#"{{"v":1,"devices":[{{"id":"d_test1","name":"Living room TV","kind":"{kind}","role":"player","hash":"{hash}","created":1,"seen":1}}]}}"#
    );
    touch(state, "devices.json", body.as_bytes());
}
