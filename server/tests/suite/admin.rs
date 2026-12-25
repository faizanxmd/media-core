//! The admin page's server side: TMDB matching (strict on its own, by hand when asked),
//! missing episodes, what's playing, recent problems, and the machine and release numbers.
//! TMDB and GitHub are stand-ins on loopback; nothing leaves the machine.

use crate::util;

use playback::source::ProtocolDemuxer;
use server::Config;
use shared::bytes::HttpOptions;
use shared::container::Demuxer;
use shared::json::Value;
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
    core: server::Handle,
    http: server::doors::http::HttpHandle,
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
        server::doors::auth::hash_token(KEY),
        server::doors::auth::hash_token(ADMIN),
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

/// What the manager's page is told of a title's files on the server.
fn on_server(at: SocketAddr, title: &str) -> Value {
    let all = get(at, "/api/v2/library", Some(ADMIN)).json();
    let titles = all.get("titles").unwrap().arr();
    let it = titles.iter().find(|t| t.s("title") == title);
    let it = it.unwrap_or_else(|| panic!("{title} not in {}", all.to_json()));
    it.get("on_server").unwrap().clone()
}

#[test]
fn matching_strict_by_itself_by_hand_when_asked_and_missing_episodes() {
    let s = setup();
    let a = s.http.addr();

    // Before the first lookup everything is pending.
    assert_eq!(on_server(a, "Arrival").s("match"), "pending");
    assert_eq!(
        post_json(a, "/api/tmdb/sync", Some(ADMIN), "{}").status,
        200
    );
    assert_eq!(on_server(a, "Arrival").s("match"), "ok");
    // TMDB's first answer for a home video is an unrelated film: left for a person.
    let ghost = on_server(a, "ghost.of.the.thing");
    assert_eq!(ghost.s("match"), "none");

    // Missing episodes: S1E2-3 (aired, not here) and S2E1 (S2E2 hasn't aired; S3 is to come).
    let dark = on_server(a, "Dark");
    assert_eq!((dark.s("match"), dark.n("missing")), ("ok", 3.0));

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
    assert_eq!(on_server(a, "ghost.of.the.thing").s("match"), "ok");
    let page = get(a, &format!("/api/v1/item/{ghost_id}"), Some(KEY)).json();
    let meta = page.get("item").unwrap().get("meta").unwrap();
    assert_eq!(meta.s("title"), "Star Wars");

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
    let mut d = ProtocolDemuxer::open(&s.core.url(film), opts).unwrap();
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
    assert!(ProtocolDemuxer::open(&missing, opts).is_err());
    assert!(ProtocolDemuxer::open(&s.core.url(film), HttpOptions::default()).is_err());
    let wrong = HttpOptions {
        headers: vec![("Authorization".into(), "Bearer wrong".into())],
        ..HttpOptions::default()
    };
    assert!(ProtocolDemuxer::open(&s.core.url(film), wrong).is_err());
    let t = Instant::now();
    let problems = loop {
        let e = get(a, "/api/v2/journal/problems", Some(ADMIN)).json();
        if !e.get("problems").unwrap().arr().is_empty() || t.elapsed() > Duration::from_secs(5) {
            break e;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let list = problems.get("problems").unwrap().arr();
    assert_eq!(list.len(), 1, "{}", problems.to_json());
    assert_eq!(list[0].s("kind"), "stream");
    assert!(
        list[0].s("message").contains("Gone"),
        "{}",
        list[0].s("message")
    );
    assert_eq!(
        post_json(a, "/api/v2/journal/problems/clear", Some(ADMIN), "{}").status,
        200
    );
    assert!(get(a, "/api/v2/journal/problems", Some(ADMIN))
        .json()
        .get("problems")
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

    // An HTTP `/api/v1/stream/{id}` response cleans up its active-stream counter when done.
    let film_id = server::library::folder::path_id(film);
    let playing = || s.core.app().activity.is_playing();
    assert!(!playing());
    let r = get(a, &format!("/api/v1/stream/{film_id}"), Some(KEY));
    assert_eq!(r.status, 200);
    assert!(!r.body.is_empty());
    let wait = Instant::now();
    while playing() && wait.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!playing());
}

#[test]
fn a_deleted_film_is_no_longer_warm() {
    let s = setup();
    let a = s.http.addr();

    let arrival_id = on_server(a, "Arrival").s("id").to_string();
    let ghost_id = on_server(a, "ghost.of.the.thing").s("id").to_string();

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

#[cfg(unix)]
#[test]
fn a_replaced_film_is_noticed_with_its_size_and_mtime_kept() {
    use server::playing::films::Place;
    use server::playing::shelf::Key;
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

#[test]
fn cache_evict_requires_confirm_refuses_active_and_preserves_watch_progress() {
    let s = setup();
    let a = s.http.addr();
    let app = s.core.app();
    let cache = app.cache.as_ref().expect("cache enabled in setup");
    let lib = &app.library;

    let size = 64 << 20;
    let film = "Cold.Test.Film.2024.2160p.mkv";
    let torrent = server::torbox::Torrent {
        id: 9,
        name: film.into(),
        hash: "deadbeef".into(),
        size,
        progress: 1.0,
        state: "cached".into(),
        cached: true,
        ready: true,
        files: vec![server::torbox::TorrentFile {
            id: 1,
            name: film.into(),
            short_name: film.into(),
            size,
            is_video: true,
        }],
    };
    lib.sync_torbox_torrents(&[torrent], &Default::default())
        .unwrap();
    let found = lib.by_app_id("tb_9_1").unwrap().unwrap();
    let (file, edition) = (found.file.unwrap(), found.edition.unwrap());
    let cache_key_str = "tb_deadbeef_1";
    let key = streaming::CacheKey::new(cache_key_str.to_string(), size);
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
    let report = server::library::Report {
        pos_ms: 1_234_000,
        dur_ms: 7_200_000,
        at: 100.0,
        ..Default::default()
    };
    lib.report_progress("default", "tb_9_1", &report).unwrap();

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
        server::playing::activity::Over::Protocol,
        true,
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
    let app_id = server::library::folder::path_id("Movies/Arrival (2016)/Arrival (2016).mkv");
    let file = lib
        .by_app_id(&app_id)
        .unwrap()
        .expect("v1 alias exists")
        .file
        .expect("file exists");

    // Write a synthetic MCK2 checkpoint with 64/690 frames.
    let cp = server::pictures::unfinished::part_path(&v2, &file.id);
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

    // /api/v2/journal/plays reports the 64/690 checkpoint with partial_available = true.
    let diag_resp = get(a, "/api/v2/journal/plays", Some(ADMIN));
    assert_eq!(diag_resp.status, 200);
    let diag = diag_resp.json();
    let jobs = diag.get("thumbs").unwrap().get("jobs").unwrap().arr();
    let j = jobs
        .iter()
        .find(|j| j.s("file_id") == file.id)
        .expect("checkpoint visible in /api/v2/journal/plays thumbs");
    assert_eq!(
        (j.n("done"), j.n("total"), j.n("frames")),
        (64.0, 690.0, 64.0)
    );
    assert_eq!(j.get("partial_available").and_then(Value::bool), Some(true));

    // /api/v1/thumbs/{app_id}?v=2 serves a valid partial MCT2 strip with X-Thumbs-Partial: 1.
    let thumb_resp = get(a, &format!("/api/v1/thumbs/{app_id}?v=2"), Some(KEY));
    assert_eq!(thumb_resp.status, 200);
    assert_eq!(thumb_resp.header("x-thumbs-partial"), Some("1"));
    let strip = server::pictures::strip::read(&thumb_resp.body).expect("valid MCT2 strip");
    assert_eq!(strip.len(), 64);

    // An app that has them all is told there is nothing new; one that has fewer gets them.
    let have = |n: usize| {
        let ask = format!("/api/v1/thumbs/{app_id}?v=2&have={n}");
        get(a, &ask, Some(KEY)).status
    };
    assert_eq!((have(64), have(12)), (204, 200));
}

/// The Web Manager comes before pairing, with everything its page names, and the older one is
/// still beside it. The library itself still asks who is looking.
#[test]
fn the_web_manager_is_there_before_pairing_and_the_old_one_beside_it() {
    let s = setup();
    let a = s.http.addr();
    let page = get(a, "/", None);
    assert_eq!(page.status, 200);
    assert!(page
        .header("content-type")
        .unwrap()
        .starts_with("text/html"));
    let page = page.text();
    let parts: Vec<&str> = page.split('"').filter(|w| w.starts_with("/web/")).collect();
    assert!(parts.len() >= 4, "{page}");
    for part in parts {
        let r = get(a, part, None);
        assert_eq!(r.status, 200, "{part}");
        let kind = match part.rsplit_once('.').unwrap().1 {
            "js" => "text/javascript",
            "css" => "text/css",
            "woff2" => "font/woff2",
            _ => "image/svg+xml",
        };
        assert!(
            r.header("content-type").unwrap().starts_with(kind),
            "{part}"
        );
    }
    assert_eq!(get(a, "/?q=low%20tide", None).text(), page);
    assert_eq!(get(a, "/index.html", None).text(), page);
    assert_eq!(get(a, "/web/nothing.js", None).status, 404);
    let old = get(a, "/old", None);
    assert_eq!(old.status, 200);
    assert!(old.text().contains("id=\"setupForm\"") && !page.contains("setupForm"));
    assert_eq!(get(a, "/api/v2/library", None).status, 401);
    assert_eq!(get(a, "/api/v2/library", Some(KEY)).status, 403);
}
