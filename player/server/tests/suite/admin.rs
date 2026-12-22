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
    lib: Library,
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
        lib,
        core,
        http,
        _mocks: vec![tm, gh],
    }
}

fn find<'a>(list: &'a Value, title: &str) -> &'a Value {
    list.arr()
        .iter()
        .find(|v| v.s("title") == title)
        .unwrap_or_else(|| panic!("{title} not in {}", list.to_json()))
}

#[test]
fn matching_strict_by_itself_by_hand_when_asked_and_missing_episodes() {
    let s = setup();
    let a = s.http.addr();

    // Before the first lookup everything is pending.
    let lib = get(a, "/api/library", Some(ADMIN)).json();
    assert_eq!(
        find(lib.get("movies").unwrap(), "Arrival").s("match"),
        "pending"
    );

    assert_eq!(
        post_json(a, "/api/tmdb/sync", Some(ADMIN), "{}").status,
        200
    );
    let lib = get(a, "/api/library", Some(ADMIN)).json();
    let movies = lib.get("movies").unwrap();
    assert_eq!(find(movies, "Arrival").s("match"), "ok");
    // The file name alone, never the folders above it.
    assert_eq!(find(movies, "Arrival").s("file"), "Arrival (2016).mkv");
    // TMDB's first answer for a home video is an unrelated film: left for a person.
    let ghost = find(movies, "ghost.of.the.thing");
    assert_eq!(ghost.s("match"), "none");
    assert!(ghost.get("meta").is_none());

    // Missing episodes: S1E2-3 (aired, not here) and S2E1 (S2E2 hasn't aired; S3 is to come).
    let dark = find(lib.get("shows").unwrap(), "Dark");
    assert_eq!(dark.s("match"), "ok");
    assert_eq!(dark.n("missing_count"), 3.0);
    let gaps: Vec<(f64, Vec<f64>)> = dark
        .get("missing")
        .unwrap()
        .arr()
        .iter()
        .map(|g| {
            let eps = g
                .get("episodes")
                .unwrap()
                .arr()
                .iter()
                .map(|e| e.num().unwrap())
                .collect();
            (g.n("season"), eps)
        })
        .collect();
    assert_eq!(gaps, vec![(1.0, vec![2.0, 3.0]), (2.0, vec![1.0])]);

    // Search: candidates for a person, by an item's own title or a typed one.
    let ghost_id = ghost.s("id").to_string();
    let r = get(a, &format!("/api/tmdb/search?id={ghost_id}"), Some(ADMIN)).json();
    assert_eq!(r.s("kind"), "movie");
    assert_eq!(r.get("results").unwrap().arr().len(), 2);
    let r = get(a, "/api/tmdb/search?q=Arrival&kind=movie", Some(ADMIN)).json();
    let first = &r.get("results").unwrap().arr()[0];
    assert_eq!(
        (
            first.n("tmdb"),
            first.s("title"),
            first.n("year"),
            first.s("poster")
        ),
        (329865.0, "Arrival", 2016.0, "/arr.jpg")
    );
    assert_eq!(
        get(a, "/api/tmdb/search?kind=movie", Some(ADMIN)).status,
        400
    );

    // Picking one: the details arrive at once and stay through later syncs.
    let r = post_json(
        a,
        "/api/library/match",
        Some(ADMIN),
        &format!(r#"{{"id":"{ghost_id}","tmdb":11}}"#),
    );
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(
        r.json()
            .get("item")
            .unwrap()
            .get("meta")
            .unwrap()
            .s("title"),
        "Star Wars"
    );
    assert_eq!(
        post_json(a, "/api/tmdb/sync", Some(ADMIN), "{}").status,
        200
    );
    let lib = get(a, "/api/library", Some(ADMIN)).json();
    let ghost = find(lib.get("movies").unwrap(), "ghost.of.the.thing");
    assert_eq!(
        (ghost.s("match"), ghost.get("pinned").and_then(Value::bool)),
        ("ok", Some(true))
    );
    assert_eq!(ghost.get("meta").unwrap().s("title"), "Star Wars");

    // Only films and shows, and only known items.
    let r = post_json(
        a,
        "/api/library/match",
        Some(ADMIN),
        r#"{"id":"000000000000","tmdb":11}"#,
    );
    assert_eq!(r.status, 404);
    drop(s.lib);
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
fn a_deleted_film_is_no_longer_warm() {
    let s = setup();
    let a = s.http.addr();

    let lib = get(a, "/api/library", Some(ADMIN)).json();
    let arrival_id = find(lib.get("movies").unwrap(), "Arrival")
        .s("id")
        .to_string();
    let ghost_id = find(lib.get("movies").unwrap(), "ghost.of.the.thing")
        .s("id")
        .to_string();

    s.core.warm(&arrival_id).unwrap();
    s.core.warm(&ghost_id).unwrap();
    assert_eq!(s.core.cached_films(), 2);

    let del = post_json(
        a,
        "/api/library/delete",
        Some(ADMIN),
        &format!(r#"{{"id":"{arrival_id}"}}"#),
    );
    assert_eq!(del.status, 200, "{}", del.text());
    assert!(!s.core.is_warm(&arrival_id) && s.core.is_warm(&ghost_id));

    // So does unlinking a file outside the app.
    std::fs::remove_file(s.lib.root.join("Movies/ghost.of.the.thing/ghost.mkv")).unwrap();
    assert!(!s.core.is_warm(&ghost_id));
}

/// A file server on loopback that answers `Range` requests, as download hosts do.
fn range_server(body: Vec<u8>, name: &'static str) -> Mock {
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
            let mut range = None;
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                    break;
                }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    let (a, b) = v.trim().split_once('-').unwrap();
                    range = Some((
                        a.parse::<usize>().unwrap(),
                        if b.is_empty() {
                            body.len() - 1
                        } else {
                            b.parse::<usize>().unwrap()
                        },
                    ));
                }
            }
            let (a, b) = range.unwrap_or((0, body.len() - 1));
            let b = b.min(body.len() - 1);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nContent-Type: video/x-matroska\r\nContent-Disposition: attachment; filename=\"{name}\"\r\nConnection: close\r\n\r\n",
                body.len(),
                b + 1 - a
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(&body[a..=b]);
        }
    });
    Mock {
        addr,
        stop,
        thread: Some(thread),
    }
}

#[test]
fn checking_a_link_reads_its_details_without_downloading() {
    let s = setup();
    let a = s.http.addr();
    let clip = std::fs::read(data("clip.mkv")).unwrap();
    let size = clip.len();
    let srv = range_server(clip, "Arrival.2016.1080p.WEB-DL.mkv");
    let body = format!(r#"{{"url":"http://{}/dl/123"}}"#, srv.addr);

    // Only admins may make the engine fetch links.
    assert_eq!(post_json(a, "/api/probe", Some(KEY), &body).status, 403);

    let r = post_json(a, "/api/probe", Some(ADMIN), &body);
    assert_eq!(r.status, 200, "{}", r.text());
    let v = r.json();
    assert_eq!(v.s("name"), "Arrival.2016.1080p.WEB-DL.mkv");
    assert_eq!(v.n("size"), size as f64);
    assert_eq!(v.get("resumes").and_then(Value::bool), Some(true));
    let g = v.get("guess").unwrap();
    assert_eq!(
        (g.s("kind"), g.s("title"), g.n("year")),
        ("movie", "Arrival", 2016.0)
    );
    let m = v.get("media").expect("details from the start of the file");
    assert!(m.n("dur") > 0.0, "{}", v.to_json());
    assert!(!m.s("vcodec").is_empty());
    // Nothing queued.
    let jobs = get(a, "/api/jobs", Some(ADMIN)).json();
    assert!(jobs.get("jobs").unwrap().arr().is_empty());
}

#[cfg(unix)]
#[test]
fn a_replaced_film_is_noticed_with_its_size_and_mtime_kept() {
    use core_engine::films::Place;
    use core_engine::media::Key;
    use std::fs;
    let s = setup();
    let film = s.lib.root.join("Movies/ghost.of.the.thing/ghost.mkv");
    let key = || Key::of(&Place::Disk(film.clone())).unwrap();
    let ghost = "Movies/ghost.of.the.thing/ghost.mkv";
    s.core.warm(ghost).unwrap();
    assert!(s.core.is_warm(ghost));
    let m = fs::metadata(&film).unwrap();
    let new = film.with_extension("tmp");
    fs::write(&new, vec![0; m.len() as usize]).unwrap();
    fs::File::open(&new)
        .unwrap()
        .set_modified(m.modified().unwrap())
        .unwrap();
    fs::rename(new, &film).unwrap();
    assert!(!s.core.is_warm(ghost));
    assert!(s.core.warm(ghost).is_err());

    let side = film.with_extension("mc.audio.m4a");
    fs::write(&side, b"old").unwrap();
    let stamp = fs::metadata(&side).unwrap().modified().unwrap();
    let before = key();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&side, b"new").unwrap();
    fs::File::open(&side).unwrap().set_modified(stamp).unwrap();
    assert_ne!(before, key());
    let before = key();
    fs::write(&side, b"longer").unwrap();
    assert_ne!(before, key());
}

/// Keep the downloader alive while the engine reopens its persisted queue.
#[test]
#[ignore = "requires aria2c"]
fn real_download_survives_queue_reload_and_imports_once() {
    use core_engine::catalog::path_id;
    use core_engine::ingest::NewJob;
    use std::process::{Child, Command};

    struct Downloader(Child);
    impl Drop for Downloader {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let lib = Library::new();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let secret = core_engine::auth::rand_hex(16);
    let mut daemon = Downloader(
        Command::new("aria2c")
            .current_dir(&lib.dir)
            .env_clear()
            .env("HOME", &lib.dir)
            .args([
                "--no-conf",
                "--enable-rpc",
                "--rpc-listen-all=false",
                "--disable-ipv6",
                "--enable-dht=false",
                "--enable-dht6=false",
                "--console-log-level=warn",
            ])
            .arg(format!("--rpc-listen-port={port}"))
            .arg(format!("--rpc-secret={secret}"))
            .spawn()
            .expect("install aria2 to run this integration test"),
    );
    let open = || {
        lib.serve_with(|cfg| {
            cfg.state = Some(lib.dir.join("state"));
            cfg.aria2_url = Some(format!("http://127.0.0.1:{port}/jsonrpc"));
            cfg.aria2_secret = Some(secret.clone());
        })
    };
    let core = open();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !core.app().ingest.aria2_ok() {
        assert!(daemon.0.try_wait().unwrap().is_none(), "aria2c exited");
        assert!(Instant::now() < deadline, "aria2c did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    let clip = std::fs::read(data("clip.mkv")).unwrap();
    let source = range_server(clip.clone(), "clip.mkv");
    let request = || NewJob {
        url: format!("http://{}/clip.mkv", source.addr),
        kind: "movie".into(),
        title: "A Film".into(),
        year: 2024,
        season: 0,
        episode: 0,
        source: String::new(),
    };
    let job = core.app().ingest.add_job(request()).unwrap();
    drop(core);
    let core = open();
    let retry = core.app().ingest.add_job(request()).unwrap();
    assert_eq!(retry.id, job.id);
    assert_eq!(retry.gid, job.gid);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !core.app().poll_ingest() {
        let jobs = core.app().ingest.list();
        assert!(jobs[0].is_active() && Instant::now() < deadline, "{jobs:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(core.app().catalog().get(&path_id(FILM)).is_some());
    assert!(
        std::fs::read(lib.root.join(FILM)).unwrap() == clip,
        "import changed the clip"
    );
    assert!(!lib.root.join(".incoming").join(&job.id).exists());
    drop(core);
    let jobs = open().app().ingest.list();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, "done");
    assert_eq!(jobs[0].placed, [FILM]);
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
    let dir = cache.config().dir.as_ref().unwrap();
    let data_file = dir.join(format!("{stem}.data"));
    let map_file = dir.join(format!("{stem}.map"));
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

    // An app that has them all is told there is nothing new; one that has fewer gets them.
    let have = |n: usize| {
        let ask = format!("/api/v1/thumbs/{v1_id}?v=2&have={n}");
        get(a, &ask, Some(KEY)).status
    };
    assert_eq!((have(64), have(12)), (204, 200));
}
