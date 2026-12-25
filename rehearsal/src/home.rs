//! The home the evening happens in: the real server over a pretend TorBox, with an empty
//! cache of its own, and the server's own doors for the apps.

use crate::film::Film;
use crate::torbox::TorBox;
use server::pictures::{strip, unfinished};
use server::{Config, Handle, Router, Server};
use shared::json::{self, Value};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The offline film's place in the library.
pub const OFFLINE: &str = "Movies/An Offline Film (2020)/An Offline Film (2020).mkv";

/// How fast TorBox can be here: all of it together, and one connection alone.
#[derive(Clone, Copy)]
pub struct Line {
    pub mbps: f64,
    pub connection_mbps: f64,
}

/// Everything this run writes is in here. Removed at the very end: a server that has been
/// shut down may still write its last lines.
///
/// Two at once jam a slow disk, and every film "never" starts: the second waits here.
pub fn place() -> PathBuf {
    static ALONE: OnceLock<File> = OnceLock::new();
    ALONE.get_or_init(|| {
        let lock = File::create(std::env::temp_dir().join("rehearsal.lock")).unwrap();
        if lock.try_lock().is_err() {
            eprintln!("another rehearsal is playing: waiting for it to end");
            lock.lock().unwrap();
        }
        lock
    });
    std::env::temp_dir().join(format!("rehearsal-{}", std::process::id()))
}

pub struct Home {
    pub torbox: TorBox,
    pub server: Handle,
    http: server::doors::http::HttpHandle,
}

impl Home {
    pub fn new(films: Vec<Arc<Film>>, line: Line, offline: Option<&PathBuf>) -> Home {
        Home::with_router(films, line, offline, true)
    }

    /// `router`: whether the home's router tells how much comes in.
    pub fn with_router(
        films: Vec<Arc<Film>>,
        line: Line,
        offline: Option<&PathBuf>,
        router: bool,
    ) -> Home {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = place().join(N.fetch_add(1, Relaxed).to_string());
        let root = dir.join("library");
        std::fs::create_dir_all(&root).unwrap();
        if let Some(f) = offline {
            let to = root.join(OFFLINE);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::hard_link(f, to).unwrap();
        }
        let torbox = TorBox::open(films, line.mbps, line.connection_mbps);
        let mut cfg = Config::new(&root);
        cfg.open = true;
        cfg.state = Some(dir.join("state"));
        cfg.torbox_key = Some("made-up-key".into());
        cfg.torbox_api_base = Some(format!("http://{}", torbox.api));
        if router {
            cfg.router = Router::At(format!("http://{}/about", torbox.router));
        }
        cfg.activity_cooldown = Duration::from_secs(2);
        let server = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
        let http = server::doors::http::Http::bind("127.0.0.1:0", server.clone())
            .unwrap()
            .spawn();
        let home = Home {
            torbox,
            server,
            http,
        };
        home.settle();
        home
    }

    /// Lists the films, and waits until the server has read their details, as it does once
    /// for every new film.
    fn settle(&self) {
        let began = Instant::now();
        let mut last = (0, Instant::now());
        self.cloud_films();
        while last.1.elapsed() < Duration::from_millis(1500) {
            assert!(began.elapsed() < Duration::from_secs(60), "never settled");
            std::thread::sleep(Duration::from_millis(50));
            let sent = self.torbox.sent();
            if sent != last.0 {
                last = (sent, Instant::now());
            }
        }
    }

    pub fn http(&self) -> SocketAddr {
        self.http.addr()
    }

    pub fn get(&self, path: &str) -> Value {
        let mut s = TcpStream::connect(self.http()).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.http()
        )
        .unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{path}: {raw}");
        json::parse(body).unwrap()
    }

    /// The TorBox films' ids, by name.
    pub fn cloud_films(&self) -> Vec<String> {
        let all = self.get("/api/v1/movies");
        let mut films: Vec<(String, String)> = all
            .get("items")
            .unwrap()
            .arr()
            .iter()
            .filter(|v| v.s("source") == "torbox")
            .map(|v| (v.s("title").to_string(), v.s("id").to_string()))
            .collect();
        films.sort();
        films.into_iter().map(|f| f.1).collect()
    }

    /// How many scrub pictures a film has by now, and how many it should have.
    pub fn pictures(&self, film: &str) -> (usize, usize) {
        let app = self.server.app();
        let v2 = app.v2_dir().unwrap();
        let file = app.library.by_app_id(film).unwrap().unwrap().file;
        let id = file.unwrap().id;
        if let Some(n) = strip::count_at(&strip::strip_path(&v2, &id)) {
            return (n, n);
        }
        let so_far = unfinished::progress(&unfinished::part_path(&v2, &id));
        so_far.map_or((0, 0), |p| (p.pictures, p.total))
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.server.shutdown();
        self.torbox.close();
    }
}
