//! What an admin sees and does, past what the book of doors (`doors.rs`) shows: what is
//! playing, recent problems, checking links, and clearing the cache without losing a place.

use crate::common;
use crate::util::pretend::{self, Fake};
use crate::util::*;

use playback::source::ProtocolDemuxer;
use server::json::Value;
use server::Config;
use shared::bytes::HttpOptions;
use shared::container::Demuxer;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

const KEY: &str = "mc_made-up-test-key-0002";
const ADMIN: &str = "mc_made-up-admin-key-0003";

struct Setup {
    lib: Library,
    core: server::Handle,
    http: server::doors::http::HttpHandle,
    _others: [Fake; 2],
}

fn setup() -> Setup {
    let tm = Fake::start(Arc::new(pretend::tmdb));
    let gh = Fake::start(Arc::new(|_, _, _| Some(r#"{"tag_name":"v99.0.0"}"#.into())));
    let lib = Library::new();
    lib.add("clip.mkv", "Movies/Arrival (2016)/Arrival (2016).mkv");
    lib.add("clip.mkv", "Movies/ghost.of.the.thing/ghost.mkv");
    lib.add("clip.mkv", "TV Shows/Dark/Season 01/Dark - S01E01.mkv");
    let state = lib.dir.join("state");
    let tv = ("d_tv", "Living room TV", "tv", "player", KEY);
    pair_devices(&state, &[tv, ("d_admin", "Laptop", "web", "admin", ADMIN)]);
    let (t, g) = (tm.addr, gh.addr);
    let core = lib.serve_with(|c: &mut Config| {
        c.state = Some(state);
        c.tmdb_key = Some("made-up-key".into());
        c.tmdb_api_base = Some(format!("http://{t}/3"));
        c.tmdb_img_base = Some(format!("http://{t}/img"));
        c.releases_url = Some(format!("http://{g}"));
    });
    let http = serve_http(&core);
    Setup {
        lib,
        core,
        http,
        _others: [tm, gh],
    }
}

fn find<'a>(list: &'a Value, title: &str) -> &'a Value {
    list.arr()
        .iter()
        .find(|v| v.s("title") == title)
        .unwrap_or_else(|| panic!("{title} not in {}", list.to_json()))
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

    // An HTTP `/api/v1/stream/{id}` response cleans up its active-stream counter when done.
    let film_id = server::library::catalog::path_id(film);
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

/// `body` on loopback, at an address that ends in `name`.
fn files(body: Vec<u8>, name: &str) -> (common::Server, String) {
    let srv = common::serve(Arc::new(body), common::Mood::KeepAlive);
    let base = srv.url.rsplit_once('/').unwrap().0;
    let url = format!("{base}/{name}");
    (srv, url)
}

#[test]
fn checking_a_link_reads_its_details_without_downloading() {
    let s = setup();
    let a = s.http.addr();
    let clip = std::fs::read(data("clip.mkv")).unwrap();
    let size = clip.len();
    let (_srv, url) = files(clip, "Arrival.2016.1080p.WEB-DL.mkv");
    let body = format!(r#"{{"url":"{url}"}}"#);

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
    use server::playing::films::Place;
    use server::playing::media::Key;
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

/// Keep the downloader alive while the server reopens its persisted queue.
#[test]
#[ignore = "requires aria2c"]
fn real_download_survives_queue_reload_and_imports_once() {
    use server::library::catalog::path_id;
    use server::saving::filing::NewJob;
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
    let secret = server::doors::auth::rand_hex(16);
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
    while !core.app().filing.aria2_ok() {
        assert!(daemon.0.try_wait().unwrap().is_none(), "aria2c exited");
        assert!(Instant::now() < deadline, "aria2c did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    let clip = std::fs::read(data("clip.mkv")).unwrap();
    let (_srv, url) = files(clip.clone(), "clip.mkv");
    let request = || NewJob {
        url: url.clone(),
        kind: "movie".into(),
        title: "A Film".into(),
        year: 2024,
        season: 0,
        episode: 0,
        source: String::new(),
    };
    let job = core.app().filing.add_job(request()).unwrap();
    drop(core);
    let core = open();
    let retry = core.app().filing.add_job(request()).unwrap();
    assert_eq!(retry.id, job.id);
    assert_eq!(retry.gid, job.gid);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !core.app().poll_filing() {
        let jobs = core.app().filing.list();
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
    let jobs = open().app().filing.list();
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
        .create_title(&server::library::NewTitle {
            kind: server::library::TitleKind::Movie,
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
            &server::library::FileFacts {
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
    let key = streaming::CacheKey::new(cache_key_str.to_string(), size as u64);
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
        &server::library::Report {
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

    // Active playback refused with 409.
    let guard = app.activity.register(
        server::playing::activity::StreamKind::CloudCore,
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
    let v1_id = server::library::catalog::path_id("Movies/Arrival (2016)/Arrival (2016).mkv");
    let file = lib
        .resolve_v1_id(&v1_id)
        .unwrap()
        .expect("v1 alias exists")
        .file
        .expect("file exists");

    // Write a synthetic MCK2 checkpoint with 64/690 frames.
    let cp = server::pictures::making::part_path(&v2, &file.id);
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
    let strip = server::pictures::strip::decode(&thumb_resp.body).expect("valid MCT2 strip");
    assert_eq!(strip.frames.len(), 64);

    // An app that has them all is told there is nothing new; one that has fewer gets them.
    let have = |n: usize| {
        let ask = format!("/api/v1/thumbs/{v1_id}?v=2&have={n}");
        get(a, &ask, Some(KEY)).status
    };
    assert_eq!((have(64), have(12)), (204, 200));
}
