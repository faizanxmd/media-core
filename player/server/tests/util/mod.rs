//! A throwaway library folder with the player's test clips in it, and a server over it.
#![allow(dead_code)]

use core_engine::{Config, Handle, Server};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/data")
        .join(name)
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

/// How the proxy treats one connection: the server's bytes wait `delay` before they start
/// coming, and stop (the connection cut) after `cut` of them.
#[derive(Clone, Copy, Debug, Default)]
pub struct Leg {
    pub delay: Duration,
    pub cut: Option<usize>,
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
        if to.write_all(&buf[..n]).is_err() {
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
