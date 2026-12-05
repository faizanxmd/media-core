//! Phase 3B integration tests:
//! - Mock `aria2c` JSON-RPC download → atomic library placement → instant `core://` playback
//! - Job actions (pause, resume, cancel, clear) and atomic rollback / overwrite refusal
//! - Safe library delete, `/api/system`, and minimal `/api/tools` (`aria2c` + `7z` only)

mod util;

use core_engine::http::Http;
use core_engine::ingest::{place_downloaded, Job};
use core_engine::json::{self, Value};
use core_engine::{Config, Server};
use coreplayer::container::Demuxer;
use coreplayer::io::HttpOptions;
use coreplayer::stream::CoreStreamDemuxer;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use util::data;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let id = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("core-engine-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn req(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();

    let mut r = BufReader::new(s);
    let mut status_line = String::new();
    r.read_line(&mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).unwrap() == 0 || l == "\r\n" || l == "\n" {
            break;
        }
    }
    let mut out = String::new();
    r.read_to_string(&mut out).unwrap();
    (status, out)
}

struct MockAria {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<HashMap<String, (String, PathBuf)>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockAria {
    fn start(src_video: PathBuf) -> Self {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let state: Arc<Mutex<HashMap<String, (String, PathBuf)>>> = Arc::default();
        let state_bg = state.clone();
        let next_gid = AtomicU64::new(1);

        let thread = std::thread::spawn(move || {
            ln.set_nonblocking(true).ok();
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = ln.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).ok();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if r.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" || l == "\n" {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            clen = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; clen];
                if r.read_exact(&mut body).is_err() {
                    continue;
                }
                let v = json::parse(std::str::from_utf8(&body).unwrap_or("{}")).unwrap();
                let method = v.s("method");
                let params = v.get("params").map(Value::arr).unwrap_or_default();
                // Strip leading "token:..." if present.
                let p = if params
                    .first()
                    .and_then(Value::str)
                    .is_some_and(|s| s.starts_with("token:"))
                {
                    &params[1..]
                } else {
                    params
                };

                let result = match method {
                    "aria2.getVersion" => {
                        let mut o = Value::obj();
                        o.push("version", "1.37.0");
                        o
                    }
                    "aria2.addUri" => {
                        let gid = format!("gid_{}", next_gid.fetch_add(1, Ordering::Relaxed));
                        let dir = PathBuf::from(p[1].s("dir"));
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = std::fs::copy(&src_video, dir.join("clip.mkv"));
                        let _ = std::fs::write(
                            dir.join("clip.en.srt"),
                            "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
                        );
                        state_bg
                            .lock()
                            .unwrap()
                            .insert(gid.clone(), ("active".into(), dir));
                        Value::from(gid)
                    }
                    "aria2.tellStatus" => {
                        let gid = p[0].s("");
                        let gid_str = p[0].str().unwrap_or(gid);
                        let st = state_bg
                            .lock()
                            .unwrap()
                            .get(gid_str)
                            .map(|(st, _)| st.clone())
                            .unwrap_or_else(|| "removed".into());
                        let mut o = Value::obj();
                        o.push("gid", gid_str);
                        o.push("status", st);
                        o.push("totalLength", "1000");
                        o.push("completedLength", "1000");
                        o.push("downloadSpeed", "500");
                        o.push("files", Value::Arr(vec![]));
                        o
                    }
                    "aria2.forcePause" => {
                        if let Some(gid) = p[0].str() {
                            if let Some(e) = state_bg.lock().unwrap().get_mut(gid) {
                                e.0 = "paused".into();
                            }
                        }
                        Value::from("ok")
                    }
                    "aria2.unpause" => {
                        if let Some(gid) = p[0].str() {
                            if let Some(e) = state_bg.lock().unwrap().get_mut(gid) {
                                e.0 = "active".into();
                            }
                        }
                        Value::from("ok")
                    }
                    "aria2.forceRemove" | "aria2.removeDownloadResult" => {
                        if let Some(gid) = p[0].str() {
                            state_bg.lock().unwrap().remove(gid);
                        }
                        Value::from("ok")
                    }
                    _ => Value::Null,
                };
                let mut resp_obj = Value::obj();
                resp_obj.push("jsonrpc", "2.0");
                resp_obj.push("id", "mc");
                resp_obj.push("result", result);
                let raw = resp_obj.to_json();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{raw}",
                    raw.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        Self {
            addr,
            stop,
            state,
            thread: Some(thread),
        }
    }

    fn mark_complete(&self, gid: &str) {
        if let Some(e) = self.state.lock().unwrap().get_mut(gid) {
            e.0 = "complete".into();
        }
    }
}

impl Drop for MockAria {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn download_place_play_and_delete_end_to_end() {
    let dir = TempDir::new("p3b-e2e");
    let lib = dir.path().join("lib");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let aria = MockAria::start(data("clip.mkv"));

    let mut cfg = Config::new(&lib);
    cfg.state = Some(state.clone());
    cfg.open = true;
    cfg.aria2_url = Some(format!("http://{}/jsonrpc", aria.addr));
    cfg.aria2_secret = Some("secret123".into());

    let srv = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = Http::bind("127.0.0.1:0", srv.clone()).unwrap().spawn();

    // 1. /api/tools lists aria2c, 7z, and ffmpeg (for in-flight audio decode).
    let (st, body) = req(http.addr(), "GET", "/api/tools", "");
    assert_eq!(st, 200);
    let tools: Vec<String> = json::parse(&body)
        .unwrap()
        .get("tools")
        .unwrap()
        .arr()
        .iter()
        .map(|t| t.s("id").to_string())
        .collect();
    assert_eq!(tools, vec!["aria2c", "7z", "ffmpeg"]);

    // 2. /api/system reports aria2_ok = true and live engine telemetry fields.
    let (st, body) = req(http.addr(), "GET", "/api/system", "");
    assert_eq!(st, 200);
    let sys = json::parse(&body).unwrap();
    assert_eq!(sys.get("aria2_ok").and_then(Value::bool), Some(true));
    assert!(sys.get("connections").is_some());
    assert!(sys.get("cached_films").is_some());
    assert!(sys.get("bytes_out").is_some());

    // 2b. POST /api/library/rescan works for admin and GET / serves the GUI Manager.
    let (st, body) = req(http.addr(), "POST", "/api/library/rescan", "{}");
    assert_eq!(st, 200);
    assert_eq!(
        json::parse(&body).unwrap().get("ok").and_then(Value::bool),
        Some(true)
    );
    let (st, html) = req(http.addr(), "GET", "/", "");
    assert_eq!(st, 200);
    assert!(html.contains("Claim this server") && html.contains("Needs a match"));

    // 3. Queue a movie download via POST /api/jobs, test pause + resume, then complete.
    let (st, body) = req(
        http.addr(),
        "POST",
        "/api/jobs",
        r#"{"url":"https://example.invalid/clip.mkv","kind":"movie","title":"Clip","year":2024}"#,
    );
    assert_eq!(st, 200);
    let job = json::parse(&body).unwrap().get("job").unwrap().clone();
    let job_id = job.s("id").to_string();
    let gid = job.s("gid").to_string();
    assert_eq!(job.s("state"), "downloading");

    let (st, body) = req(
        http.addr(),
        "POST",
        &format!("/api/jobs/{job_id}/pause"),
        "{}",
    );
    assert_eq!(st, 200);
    assert_eq!(
        json::parse(&body).unwrap().get("job").unwrap().s("state"),
        "paused"
    );

    let (st, body) = req(
        http.addr(),
        "POST",
        &format!("/api/jobs/{job_id}/resume"),
        "{}",
    );
    assert_eq!(st, 200);
    assert_eq!(
        json::parse(&body).unwrap().get("job").unwrap().s("state"),
        "downloading"
    );

    // Complete download and poll_ingest -> atomic placement + catalog refresh.
    aria.mark_complete(&gid);
    assert!(srv.app().poll_ingest());

    // Movie + sidecar subtitle landed cleanly, .incoming cleaned up.
    assert!(lib.join("Movies/Clip (2024)/Clip (2024).mkv").is_file());
    assert!(lib.join("Movies/Clip (2024)/Clip (2024).en.srt").is_file());
    assert!(!lib.join(".incoming").join(&job_id).exists());

    // Immediately visible in /api/v1/movies with auto-probed mediainfo AND playable over core://!
    let (st, body) = req(http.addr(), "GET", "/api/v1/movies", "");
    assert_eq!(st, 200);
    let movies = json::parse(&body).unwrap();
    let item = &movies.get("items").unwrap().arr()[0];
    let item_id = item.s("id").to_string();
    assert!(item.get("info").is_some());

    let demux = CoreStreamDemuxer::open(&srv.url(&item_id), HttpOptions::default())
        .expect("plays over core://");
    assert!(!demux.info().tracks.is_empty());
    drop(demux);

    // Clear finished jobs.
    let (st, body) = req(http.addr(), "POST", "/api/clear", "{}");
    assert_eq!(st, 200);
    assert_eq!(json::parse(&body).unwrap().n("cleared") as i64, 1);

    // Delete movie safely via /api/library/delete.
    let (st, _) = req(
        http.addr(),
        "POST",
        "/api/library/delete",
        &format!(r#"{{"id":"{item_id}"}}"#),
    );
    assert_eq!(st, 200);
    assert!(!lib.join("Movies/Clip (2024)").exists());

    let (st, body) = req(http.addr(), "GET", "/api/library", "");
    assert_eq!(st, 200);
    assert!(json::parse(&body)
        .unwrap()
        .get("movies")
        .unwrap()
        .arr()
        .is_empty());

    http.shutdown();
    srv.shutdown();
}

#[test]
fn show_placement_skips_samples_and_refuses_overwrite() {
    let dir = TempDir::new("p3b-place");
    let lib = dir.path().join("lib");
    let inc = dir.path().join("inc");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&inc).unwrap();

    std::fs::write(inc.join("Show.S01E01.1080p.mkv"), b"ep1").unwrap();
    std::fs::write(inc.join("Show.S01E02.1080p.mkv"), b"ep2").unwrap();
    std::fs::write(inc.join("Show.S01E01.sample.mkv"), b"tiny").unwrap();

    let job = Job {
        id: "j_1".into(),
        url: String::new(),
        kind: "show".into(),
        title: "Dark".into(),
        year: 0,
        season: 0,
        episode: 0,
        gid: String::new(),
        state: "placing".into(),
        total_bytes: 0,
        done_bytes: 0,
        speed_bps: 0,
        error: String::new(),
        placed: Vec::new(),
        created: 0,
        updated: 0,
    };

    let placed = place_downloaded(&lib, &inc, &job).unwrap();
    assert_eq!(placed.len(), 2);
    assert!(lib
        .join("TV Shows/Dark/Season 01/Dark - S01E01.mkv")
        .is_file());
    assert!(lib
        .join("TV Shows/Dark/Season 01/Dark - S01E02.mkv")
        .is_file());

    // Placing S01E01 again refuses to overwrite.
    let inc2 = dir.path().join("inc2");
    std::fs::create_dir_all(&inc2).unwrap();
    std::fs::write(inc2.join("Show.S01E01.1080p.mkv"), b"dup").unwrap();
    let err = place_downloaded(&lib, &inc2, &job).unwrap_err();
    assert!(err.contains("already exists"), "got: {err}");
    assert_eq!(
        std::fs::read(lib.join("TV Shows/Dark/Season 01/Dark - S01E01.mkv")).unwrap(),
        b"ep1"
    );
}

#[test]
fn a_link_alone_is_enough_to_download() {
    let dir = TempDir::new("p3b-auto");
    let lib = dir.path().join("lib");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let aria = MockAria::start(data("clip.mkv"));
    let mut cfg = Config::new(&lib);
    cfg.state = Some(state);
    cfg.open = true;
    cfg.aria2_url = Some(format!("http://{}/jsonrpc", aria.addr));
    let srv = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = Http::bind("127.0.0.1:0", srv.clone()).unwrap().spawn();

    // Only the link: the job shows a title read from it while it downloads.
    let (st, body) = req(
        http.addr(),
        "POST",
        "/api/jobs",
        r#"{"url":"https://example.invalid/files/Arrival.2016.1080p.WEB-DL.mkv?sig=abc"}"#,
    );
    assert_eq!(st, 200, "{body}");
    let job = json::parse(&body).unwrap().get("job").unwrap().clone();
    assert_eq!(
        (job.s("kind"), job.s("title"), job.n("year")),
        ("auto", "Arrival", 2016.0)
    );

    // The file itself is called `clip.mkv`: the link's name says more, so it wins.
    aria.mark_complete(job.s("gid"));
    assert!(srv.app().poll_ingest());
    assert!(lib
        .join("Movies/Arrival (2016)/Arrival (2016).mkv")
        .is_file());
    assert!(lib
        .join("Movies/Arrival (2016)/Arrival (2016).en.srt")
        .is_file());
    let (_, body) = req(http.addr(), "GET", "/api/jobs", "");
    let jobs = json::parse(&body).unwrap();
    let done = &jobs.get("jobs").unwrap().arr()[0];
    assert_eq!((done.s("state"), done.s("kind")), ("done", "movie"));

    // Nothing to go on at all is refused only when a kind was given without a title.
    let (st, _) = req(
        http.addr(),
        "POST",
        "/api/jobs",
        r#"{"url":"https://example.invalid/","kind":"movie"}"#,
    );
    assert_eq!(st, 400);
    http.shutdown();
    srv.shutdown();
}
