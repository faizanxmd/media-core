//! The admin page's engine side: TMDB matching (strict on its own, by hand when asked),
//! missing episodes, what's playing, recent problems, and the machine and release numbers.
//! TMDB and GitHub are stand-ins on loopback; nothing leaves the machine.

use crate::util;

use core_engine::json::Value;
use core_engine::Config;
use coreplayer::container::Demuxer;
use coreplayer::io::HttpOptions;
use coreplayer::stream::CoreStreamDemuxer;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use util::*;

const KEY: &str = "mc_made-up-test-key-0002";
const ADMIN: &str = "mc_made-up-admin-key-0003";

/// A stand-in web server: `answer(path)` gives the body (200) or `None` (404).
struct Mock {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Mock {
    fn start(answer: fn(&str) -> Option<String>) -> Mock {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let thread = std::thread::spawn(move || {
            ln.set_nonblocking(true).unwrap();
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = ln.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                }
                let (status, body) = match answer(&path) {
                    Some(b) => ("200 OK", b),
                    None => ("404 Not Found", "{}".to_string()),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Mock {
            addr,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// TMDB as far as these tests go: "Arrival" (2016) and "Dark" exist; anything else finds
/// only an unrelated film. Dark has two seasons: three episodes aired in the first, one of
/// two in the second.
fn tmdb(path: &str) -> Option<String> {
    let p = path.split('?').next().unwrap_or("");
    let q = path.split_once("query=").map_or("", |(_, q)| q);
    let body = match p {
        "/3/search/movie" if q.starts_with("Arrival") => {
            r#"{"results":[{"id":329865,"title":"Arrival","release_date":"2016-11-11","poster_path":"/arr.jpg","overview":"Linguist meets visitors."}]}"#
        }
        "/3/search/movie" => {
            r#"{"results":[{"id":11,"title":"Star Wars","release_date":"1977-05-25"},{"id":329865,"title":"Arrival","release_date":"2016-11-11"}]}"#
        }
        "/3/search/tv" => {
            r#"{"results":[{"id":70523,"name":"Dark","first_air_date":"2017-12-01"}]}"#
        }
        "/3/movie/329865" => {
            r#"{"title":"Arrival","release_date":"2016-11-11","poster_path":"/arr.jpg"}"#
        }
        "/3/movie/11" => r#"{"title":"Star Wars","release_date":"1977-05-25"}"#,
        "/3/tv/70523/season/1" => {
            r#"{"name":"Season 1","episodes":[{"episode_number":1,"name":"Secrets","air_date":"2017-12-01"},{"episode_number":2,"name":"Lies","air_date":"2017-12-01"},{"episode_number":3,"name":"Past and Present","air_date":"2017-12-01"}]}"#
        }
        "/3/tv/70523" => {
            r#"{"name":"Dark","first_air_date":"2017-12-01","status":"Ended","seasons":[{"season_number":0,"episode_count":4,"air_date":"2017-11-01"},{"season_number":1,"episode_count":3,"air_date":"2017-12-01"},{"season_number":2,"episode_count":2,"air_date":"2019-06-21"},{"season_number":3,"episode_count":8,"air_date":"2099-01-01"}],"last_episode_to_air":{"season_number":2,"episode_number":1}}"#
        }
        _ => return None,
    };
    Some(body.to_string())
}

fn github(path: &str) -> Option<String> {
    (path == "/repos/x/y/releases/latest").then(|| r#"{"tag_name":"v99.0.0"}"#.to_string())
}

struct Setup {
    _lib: Library,
    core: core_engine::Handle,
    http: core_engine::http::HttpHandle,
    _mocks: Vec<Mock>,
}

fn setup() -> Setup {
    let tm = Mock::start(tmdb);
    let gh = Mock::start(github);
    let lib = Library::new();
    lib.add("clip.mkv", "Movies/Arrival (2016)/Arrival (2016).mkv");
    lib.add("clip.mkv", "Movies/ghost.of.the.thing/ghost.mkv");
    lib.add("clip.mkv", "TV Shows/Dark/Season 01/Dark - S01E01.mkv");
    let state = lib.dir.join("state");
    let (tv, admin) = (
        core_engine::auth::hash_token(KEY),
        core_engine::auth::hash_token(ADMIN),
    );
    touch(
        &state,
        "devices.json",
        format!(
            r#"{{"v":1,"devices":[{{"id":"d_tv","name":"Living room TV","kind":"tv","role":"player","hash":"{tv}","created":1,"seen":1}},{{"id":"d_admin","name":"Laptop","kind":"web","role":"admin","hash":"{admin}","created":1,"seen":1}}]}}"#
        )
        .as_bytes(),
    );
    let (t, g) = (tm.addr, gh.addr);
    let core = lib.serve_with(|c: &mut Config| {
        c.state = Some(state);
        c.tmdb_key = Some("made-up-key".into());
        c.tmdb_api_base = Some(format!("http://{t}/3"));
        c.tmdb_img_base = Some(format!("http://{t}/img"));
        c.releases_url = Some(format!("http://{g}/repos/x/y/releases/latest"));
    });
    let http = serve_http(&core);
    Setup {
        _lib: lib,
        core,
        http,
        _mocks: vec![tm, gh],
    }
}

#[test]
fn playing_problems_machine_and_release() {
    let s = setup();
    let a = s.http.addr();

    // A paired TV opens a film: it's listed with the device's name until it closes.
    let film = "Movies/Arrival (2016)/Arrival (2016).mkv";
    let opts = HttpOptions {
        headers: vec![("Authorization".into(), format!("Bearer {KEY}"))],
        ..HttpOptions::default()
    };
    let mut d = CoreStreamDemuxer::open(&s.core.url(film), opts).unwrap();
    let _ = d.read();
    let playing = get(a, "/api/playing", Some(ADMIN)).json();
    let p = &playing.get("playing").unwrap().arr()[0];
    assert_eq!(
        (p.s("device"), p.s("device_kind"), p.s("title")),
        ("Living room TV", "tv", "Arrival")
    );
    assert_eq!(p.s("type"), "movie");
    drop(d);
    let t = Instant::now();
    while !get(a, "/api/playing", Some(ADMIN))
        .json()
        .get("playing")
        .unwrap()
        .arr()
        .is_empty()
    {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the stream stayed listed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // A film that can't be opened is a problem worth listing; a stranger at the door isn't.
    let missing = s.core.url("Movies/Gone (2020)/Gone (2020).mkv");
    let opts = HttpOptions {
        headers: vec![("Authorization".into(), format!("Bearer {KEY}"))],
        ..HttpOptions::default()
    };
    assert!(CoreStreamDemuxer::open(&missing, opts).is_err());
    assert!(CoreStreamDemuxer::open(&s.core.url(film), HttpOptions::default()).is_err());
    let wrong = HttpOptions {
        headers: vec![("Authorization".into(), "Bearer wrong".into())],
        ..HttpOptions::default()
    };
    assert!(CoreStreamDemuxer::open(&s.core.url(film), wrong).is_err());
    let t = Instant::now();
    let events = loop {
        let e = get(a, "/api/events", Some(ADMIN)).json();
        if !e.get("events").unwrap().arr().is_empty() || t.elapsed() > Duration::from_secs(5) {
            break e;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let list = events.get("events").unwrap().arr();
    assert_eq!(list.len(), 1, "{}", events.to_json());
    assert_eq!(list[0].s("kind"), "stream");
    assert!(
        list[0].s("message").contains("Gone"),
        "{}",
        list[0].s("message")
    );
    assert_eq!(
        post_json(a, "/api/events/clear", Some(ADMIN), "{}").status,
        200
    );
    assert!(get(a, "/api/events", Some(ADMIN))
        .json()
        .get("events")
        .unwrap()
        .arr()
        .is_empty());

    // The machine, the library's size, and a newer release (looked up in the background).
    let t = Instant::now();
    let sys = loop {
        let v = get(a, "/api/system", Some(ADMIN)).json();
        if v.get("update").unwrap().get("latest").is_some() || t.elapsed() > Duration::from_secs(5)
        {
            break v;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let up = sys.get("update").unwrap();
    assert_eq!(
        (up.s("latest"), up.get("available").and_then(Value::bool)),
        ("99.0.0", Some(true))
    );
    assert_eq!((sys.n("movies"), sys.n("shows")), (2.0, 1.0));
    assert!(sys.n("library_bytes") > 0.0);
    assert!(sys.get("uptime").is_some());
    if cfg!(target_os = "linux") {
        let m = sys.get("machine").unwrap();
        assert!(m.get("disk").unwrap().n("free") > 0.0);
        assert!(m.get("memory").unwrap().n("total") > 0.0);
    }

    // Player keys don't get in.
    for path in ["/api/playing", "/api/events", "/api/tmdb/search?q=x"] {
        assert_eq!(get(a, path, Some(KEY)).status, 403, "{path}");
    }
    assert_eq!(
        post_json(a, "/api/library/match", Some(KEY), "{}").status,
        403
    );

    // An HTTP `/api/v1/stream/{id}` response cleans up its active-stream counter when done.
    let film_id = core_engine::catalog::path_id(film);
    assert_eq!(s.core.app().http_streams(), 0);
    let r = get(a, &format!("/api/v1/stream/{film_id}"), Some(KEY));
    assert_eq!(r.status, 200);
    assert!(!r.body.is_empty());
    let wait = Instant::now();
    while s.core.app().http_streams() > 0 && wait.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.core.app().http_streams(), 0);
}

#[test]
fn cache_evict_requires_confirm_refuses_active_and_preserves_watch_progress() {
    let s = setup();
    let a = s.http.addr();
    let app = s.core.app();
    let cache = app.cache.as_ref().expect("cache enabled in setup");
    let lib = &app.library;

    let title = lib
        .create_title(&core_engine::library::NewTitle {
            kind: core_engine::library::TitleKind::Movie,
            title: "Cold Test Film".into(),
            year: 2024,
            parent_id: None,
            show_id: None,
            season_num: None,
            episode_num: None,
            tmdb_id: None,
            metadata: None,
            added_at: 0,
        })
        .unwrap();
    let edition = lib.create_edition(&title.id, "4K").unwrap();
    let size = 16 * 1024 * 1024i64;
    let file = lib
        .add_file(
            &edition.id,
            "torbox:deadbeef:1:16777216",
            &core_engine::library::FileFacts {
                filename: "Cold.Test.2024.mkv".into(),
                size_bytes: size,
                duration_ms: Some(7_200_000),
                mediainfo: None,
                manifest: None,
                added_at: 0,
            },
        )
        .unwrap();
    let cache_key_str = "tb_deadbeef_1";
    let key = coreplayer::io::CacheKey::new(cache_key_str.to_string(), size as u64);
    lib.upsert_sparse_cache(&file.id, cache_key_str, 4096)
        .unwrap();
    // Create synthetic sparse cache files on disk for this inactive movie.
    let stem = key.file_stem();
    let data_file = cache.config().dir.join(format!("{stem}.data"));
    let map_file = cache.config().dir.join(format!("{stem}.map"));
    std::fs::write(&data_file, vec![0u8; 4096]).unwrap();
    std::fs::write(&map_file, vec![0u8; 64]).unwrap();

    // Save watch progress for this edition before eviction.
    lib.report_progress(
        "default",
        &edition.id,
        &core_engine::library::Report {
            pos_ms: 1_234_000,
            dur_ms: 7_200_000,
            ended: false,
            at: 100.0,
            order: None,
            file_id: Some(file.id.clone()),
            audio_pref: None,
            sub_pref: None,
        },
    )
    .unwrap();

    // Non-admin refused.
    assert_eq!(
        post_json(
            a,
            "/api/v2/cache/evict",
            Some(KEY),
            &format!(r#"{{"file_id":"{}","confirm":true}}"#, file.id)
        )
        .status,
        403
    );
    // Missing confirmation refused.
    assert_eq!(
        post_json(
            a,
            "/api/v2/cache/evict",
            Some(ADMIN),
            &format!(r#"{{"file_id":"{}"}}"#, file.id)
        )
        .status,
        400
    );
    // Active playback refused with 409.
    let guard = app.activity.register(
        core_engine::activity::StreamKind::CloudCore,
        file.id.clone(),
        "Cold Test Film",
        None,
    );
    assert_eq!(
        post_json(
            a,
            "/api/v2/cache/evict",
            Some(ADMIN),
            &format!(r#"{{"file_id":"{}","confirm":true}}"#, file.id)
        )
        .status,
        409
    );
    assert!(data_file.exists(), "active file cache must not be deleted");
    drop(guard);

    // Inactive + confirmed succeeds, deletes cache files, and preserves watch progress.
    let resp = post_json(
        a,
        "/api/v2/cache/evict",
        Some(ADMIN),
        &format!(r#"{{"file_id":"{}","confirm":true}}"#, file.id),
    );
    assert_eq!(resp.status, 200, "{}", resp.text());
    let v = resp.json();
    assert_eq!(v.get("evicted").and_then(Value::bool), Some(true));
    assert!(!data_file.exists() && !map_file.exists());
    let prog = lib.watch_state("default", &edition.id).unwrap().unwrap();
    assert_eq!(prog.pos_ms, 1_234_000, "watch progress must be preserved");
}

#[test]
fn diag_exposes_paused_thumb_checkpoint_and_thumbs_endpoint_serves_partial_strip() {
    let s = setup();
    let a = s.http.addr();
    let app = s.core.app();
    let v2 = app.v2_dir().expect("v2 dir");
    let lib = &app.library;

    // Use the existing movie in `setup()` so it already has a bound v1 id.
    let v1_id = core_engine::catalog::path_id("Movies/Arrival (2016)/Arrival (2016).mkv");
    let file = lib
        .resolve_v1_id(&v1_id)
        .unwrap()
        .expect("v1 alias exists")
        .file
        .expect("file exists");

    // Write a synthetic MCK2 checkpoint with 64/690 frames.
    let cp = core_engine::thumbs_v2::part_path(&v2, &file.id);
    std::fs::create_dir_all(cp.parent().unwrap()).unwrap();
    let mut raw = Vec::new();
    raw.extend_from_slice(b"MCK2");
    raw.extend_from_slice(&690u32.to_be_bytes());
    raw.extend_from_slice(&0u64.to_be_bytes());
    raw.extend_from_slice(&(file.size_bytes as u64).to_be_bytes());
    raw.extend_from_slice(&(file.id.len() as u16).to_be_bytes());
    raw.extend_from_slice(file.id.as_bytes());
    for i in 0..64i64 {
        raw.extend_from_slice(&(i * 10_000_000).to_be_bytes());
        let jpg = [0xFFu8, 0xD8, i as u8, 0xFF, 0xD9];
        raw.extend_from_slice(&(jpg.len() as u32).to_be_bytes());
        raw.extend_from_slice(&jpg);
    }
    std::fs::write(&cp, &raw).unwrap();

    // /api/v2/diag reports the 64/690 checkpoint with partial_available = true.
    let diag_resp = get(a, "/api/v2/diag", Some(ADMIN));
    assert_eq!(diag_resp.status, 200);
    let diag = diag_resp.json();
    let jobs = diag.get("thumbs").unwrap().get("jobs").unwrap().arr();
    let j = jobs
        .iter()
        .find(|j| j.s("file_id") == file.id)
        .expect("checkpoint visible in /api/v2/diag thumbs");
    assert_eq!(
        (j.n("done"), j.n("total"), j.n("frames")),
        (64.0, 690.0, 64.0)
    );
    assert_eq!(j.get("partial_available").and_then(Value::bool), Some(true));

    // /api/v1/thumbs/{v1_id}?v=2 serves a valid partial MCT2 strip with X-Thumbs-Partial: 1.
    let thumb_resp = get(a, &format!("/api/v1/thumbs/{v1_id}?v=2"), Some(KEY));
    assert_eq!(thumb_resp.status, 200);
    assert_eq!(thumb_resp.header("x-thumbs-partial"), Some("1"));
    let strip = core_engine::thumbs::decode(&thumb_resp.body).expect("valid MCT2 strip");
    assert_eq!(strip.frames.len(), 64);
}
