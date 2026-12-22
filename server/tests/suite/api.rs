//! What the book of doors (`doors.rs`) can't show: ways in other than a paired key, what is
//! saved on disk, reports that come out of order, discovery, and item ids on `core://`.

use crate::util;

use server::library::catalog::path_id;
use server::{Config, Handle, Server};
use std::time::Duration;
use util::*;

const KEY: &str = "mc_made-up-test-key-0001";
const EP1: &str = "TV Shows/A Show/Season 01/A Show - S01E01.mkv";
const EP2: &str = "TV Shows/A Show/Season 01/A Show - S01E02.mkv";

/// A library with one film (a real clip) and a two-episode show, and a state folder pairing
/// the device `KEY`.
fn setup(f: impl FnOnce(&mut Config)) -> (Library, Handle, server::doors::http::HttpHandle) {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    lib.add("clip.mkv", EP1);
    lib.add("clip.mp4", EP2);
    let state = lib.dir.join("state");
    pair_device(&state, KEY, "tv");
    let mut cfg = Config::new(&lib.root);
    cfg.state = Some(state);
    cfg.name = "Test Library".into();
    f(&mut cfg);
    let core = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = serve_http(&core);
    (lib, core, http)
}

fn film_id() -> String {
    path_id(FILM)
}

/// `devices.json` is read again when it changes: a new device is let in, a removed one not.
#[test]
fn devices_paired_or_removed_after_start_count_at_once() {
    let (lib, _core, http) = setup(|_| {});
    let me = |key| get(http.addr(), "/api/v1/me", Some(key)).status;
    assert_eq!((me(KEY), me("mc_second-key")), (200, 401));
    std::thread::sleep(Duration::from_millis(20));
    pair_device(&lib.dir.join("state"), "mc_second-key", "phone");
    assert_eq!((me(KEY), me("mc_second-key")), (401, 200));
}

/// The first admin of a new server is whoever has its setup code; guessing is stopped.
#[test]
fn a_new_server_is_claimed_once_by_its_setup_code() {
    let (lib, core, http) = setup(|c| {
        std::fs::remove_file(c.state.as_ref().unwrap().join("devices.json")).unwrap();
    });
    let a = http.addr();
    let claimed = || {
        get(a, "/api/setup/state", None)
            .json()
            .get("claimed")
            .unwrap()
            .bool()
    };
    let claim = |code: &str| {
        let body = format!(r#"{{"code":"{code}","name":"Laptop"}}"#);
        post_json(a, "/api/setup/claim", None, &body)
    };
    assert_eq!((claimed(), claim("AAAA-AAAA").status), (Some(false), 400));
    let code = core.app().pairing.generate_setup_code().unwrap();
    assert_eq!(claim("AAAA-AAAA").status, 403);
    let r = claim(&code);
    assert_eq!((r.status, claimed()), (200, Some(true)), "{}", r.text());
    let cookie = r.header("Set-Cookie").unwrap().split(';').next().unwrap();
    let me = request(a, "GET", "/api/v1/me", &[("Cookie", cookie)], b"").json();
    assert_eq!((me.s("name"), me.s("role")), ("Laptop", "admin"));
    assert_eq!(claim(&code).status, 409);

    std::fs::remove_file(lib.dir.join("state/devices.json")).unwrap();
    let core = lib.serve_with(|c| c.state = Some(lib.dir.join("state")));
    let (http, code) = (serve_http(&core), core.app().pairing.generate_setup_code());
    let claim = |code: &str| {
        let body = format!(r#"{{"code":"{code}"}}"#);
        post_json(http.addr(), "/api/setup/claim", None, &body).status
    };
    let told: Vec<u16> = (0..11).map(|_| claim("AAAA-AAAA")).collect();
    assert!(
        told.starts_with(&[403]) && told.ends_with(&[429]),
        "{told:?}"
    );
    assert_eq!(claim(&code.unwrap()), 429, "even the right one has to wait");
}

#[test]
fn a_stranger_cannot_ask_for_pairing_codes_without_end() {
    let (_lib, _core, http) = setup(|_| {});
    let start = || post_json(http.addr(), "/api/v1/pair/start", None, r#"{"kind":"tv"}"#).status;
    let told: Vec<u16> = (0..12).map(|_| start()).collect();
    assert!(
        told.starts_with(&[200]) && told.ends_with(&[429]),
        "{told:?}"
    );
}

#[test]
fn token_and_open_modes() {
    let (_lib, _core, http) = setup(|c| c.token = Some("made-up-token".into()));
    let a = http.addr();
    assert_eq!(get(a, "/api/v1/home", Some("made-up-token")).status, 200);
    assert_eq!(
        get(a, "/api/v1/me", Some("made-up-token")).json().s("id"),
        "token"
    );
    assert_eq!(
        get(a, "/api/v1/home", Some(KEY)).status,
        200,
        "devices still work"
    );
    assert_eq!(get(a, "/api/v1/home", Some("made-up-tokeN")).status, 401);

    // --open: this computer needs no key.
    let (_lib, _core, http) = setup(|c| c.open = true);
    assert_eq!(get(http.addr(), "/api/v1/home", None).status, 200);
}

/// In the v2 library (`<state>/v2/library.db`); the v1 `watch.json` is left alone.
#[test]
fn where_someone_stopped_is_saved_on_disk() {
    let (lib, core, http) = setup(|_| {});
    let (id, show) = (film_id(), path_id("TV Shows/A Show"));
    let send = |path: &str, body: &str| {
        let r = post_json(http.addr(), path, Some(KEY), body);
        assert_eq!(r.status, 200, "{}", r.text());
    };
    let stopped = format!(r#"{{"id":"{id}","pos":120000,"dur":19000000}}"#);
    send("/api/v1/progress", &stopped);
    let seen = format!(r#"{{"id":"{show}","watched":true}}"#);
    send("/api/v1/watched", &seen);
    core.shutdown();
    let db = server::library::Library::open(&lib.dir.join("state/v2")).unwrap();
    let saved = db.v1_watch_states("default").unwrap();
    let of = |v1: &str| saved.iter().find(|(i, _)| i == v1).map(|(_, s)| *s);
    assert_eq!(of(&id).map(|s| s.pos), Some(120000));
    assert_eq!(of(&path_id(EP1)).map(|s| s.watched), Some(true));
    assert!(!lib.dir.join("state/watch.json").exists());
}

#[test]
fn keep_alive_serves_several_requests_on_one_connection() {
    use std::io::{BufRead, BufReader, Read, Write};
    let (_lib, _core, http) = setup(|_| {});
    let mut s = std::net::TcpStream::connect(http.addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    for _ in 0..3 {
        write!(s, "GET /api/v1/hello HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        let mut len = 0;
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; len];
        r.read_exact(&mut body).unwrap();
    }
}

#[test]
fn discovery_answers_with_hello() {
    let (_lib, core, http) = setup(|_| {});
    let at = http.addr();
    let c = core.clone();
    let d = server::doors::discovery::Discover::spawn("127.0.0.1:0".parse().unwrap(), move || {
        server::doors::coming_in::about(&c, at).to_json()
    })
    .unwrap();
    let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s.send_to(b"something else", d.addr()).unwrap();
    s.send_to(server::doors::discovery::PROBE, d.addr())
        .unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = s.recv_from(&mut buf).unwrap();
    let v = server::json::parse(std::str::from_utf8(&buf[..n]).unwrap()).unwrap();
    assert_eq!(v.s("name"), "Test Library");
    assert_eq!(v.n("core_port") as u16, core.addr().port());
}

/// `core://host/<item id>` plays the item's file, with the same keys as the API.
#[test]
fn core_stream_opens_items_by_id_with_device_keys() {
    use shared::bytes::HttpOptions;
    let (_lib, core, _http) = setup(|_| {});
    let with = |key: &str| HttpOptions {
        headers: vec![("Authorization".into(), format!("Bearer {key}"))],
        ..HttpOptions::default()
    };
    let url = core.url(&film_id());
    let (_, d) = playback::source::open(&url, with(KEY)).expect("opens by id");
    assert!(d.info().duration.is_some());
    // By path, as before.
    assert!(playback::source::open(&core.url(FILM), with(KEY)).is_ok());
    // Without a known key, or for an id not in the library: refused.
    assert!(playback::source::open(&url, with("mc_wrong")).is_err());
    assert!(playback::source::open(&url, HttpOptions::default()).is_err());
    assert!(playback::source::open(&core.url("000000000000"), with(KEY)).is_err());
    assert!(core.stats().refused >= 3);
}

/// A file added after start is found on the next look.
#[test]
fn new_files_show_up() {
    let (lib, core, http) = setup(|_| {});
    let rel = "Movies/New One (2025)/New One (2025).mkv";
    lib.add("clip.mkv", rel);
    // The id resolves on core:// at once (an unknown id makes it look again).
    assert!(core.warm(&path_id(rel)).is_ok());
    let movies = get(http.addr(), "/api/v1/movies", Some(KEY)).json();
    assert_eq!(movies.get("items").unwrap().arr().len(), 2);
}

#[test]
fn a_deleted_profile_cannot_write_to_default_or_its_namesake() {
    let (_lib, core, http) = setup(|_| {});
    let ps = &core.app().profiles;
    let old = ps.create("River").unwrap().id;
    let id = film_id();
    let body = format!(r#"{{"id":"{id}","pos":50000,"dur":100000,"watched":true}}"#);
    let write = |path: &str| {
        request(
            http.addr(),
            "POST",
            path,
            &[
                ("Authorization", &format!("Bearer {KEY}")),
                ("Content-Type", "application/json"),
                ("X-Media-Core-Profile", &old),
            ],
            body.as_bytes(),
        )
    };
    assert_eq!(write("/api/v1/progress").status, 200);
    ps.delete(&old).unwrap();
    let new = ps.create("River").unwrap().id;
    assert_ne!(old, new);
    for path in ["/api/v1/progress", "/api/v1/watched"] {
        assert_eq!(write(path).status, 409);
        assert_eq!(
            post_json(
                http.addr(),
                &format!("{path}?profile={old}"),
                Some(KEY),
                &body
            )
            .status,
            409
        );
    }
    assert!(ps.watch_for(None).get(&id).is_none());
    assert!(ps.watch_for(Some(&new)).get(&id).is_none());
}

#[test]
fn out_of_order_reports_preserve_finishes_rewinds_and_rewatches() {
    let (_lib, _core, http) = setup(|_| {});
    let id = film_id();
    let send = |session: &str, seq: i64, pos: i64, ended: bool| {
        post_json(
            http.addr(),
            "/api/v1/progress",
            Some(KEY),
            &format!(
                r#"{{"id":"{id}","session":"{session}","seq":{seq},"pos":{pos},"dur":100000,"ended":{ended}}}"#
            ),
        )
    };
    assert_eq!(send("tv", 0, 0, false).status, 400);
    assert_eq!(send("tv", 2, 0, true).json().n("plays"), 1.);
    assert_eq!(
        send("tv", 1, 50000, false)
            .json()
            .get("watched")
            .unwrap()
            .bool(),
        Some(true)
    );
    assert_eq!(send("phone", 1, 70000, false).json().n("pos"), 70000.);
    assert_eq!(send("tv", 2, 0, true).json().n("pos"), 70000.);
    assert_eq!(send("phone", 3, 30000, false).json().n("pos"), 30000.);
    assert_eq!(send("phone", 2, 60000, false).json().n("pos"), 30000.);
    assert_eq!(send("phone", 4, 0, true).json().n("plays"), 2.);
}

#[test]
fn playback_sequences_are_scoped_to_the_viewer_and_episode() {
    let (_lib, core, http) = setup(|_| {});
    let profiles = &core.app().profiles;
    let river = profiles.create("River").unwrap().id;
    let sky = profiles.create("Sky").unwrap().id;
    let first = path_id(EP1);
    let second = path_id(EP2);
    let send = |viewer: &str, id: &str, seq: i64, pos: i64| {
        let res = request(
            http.addr(),
            "POST",
            "/api/v1/progress",
            &[
                ("Authorization", &format!("Bearer {KEY}")),
                ("Content-Type", "application/json"),
                ("X-Media-Core-Profile", viewer),
            ],
            format!(r#"{{"id":"{id}","session":"tv","seq":{seq},"pos":{pos},"dur":100000}}"#)
                .as_bytes(),
        );
        assert_eq!(res.status, 200, "{}", res.text());
        res.json().n("pos") as i64
    };
    assert_eq!(send(&river, &first, 8, 60000), 60000);
    assert_eq!(send(&sky, &first, 1, 30000), 30000);
    assert_eq!(send(&river, &second, 1, 45000), 45000);
    // Late completion of the first episode must leave all three positions alone.
    assert_eq!(send(&river, &first, 7, 99000), 60000);
    assert_eq!(
        profiles.watch_for(Some(&sky)).get(&first).unwrap().pos,
        30000
    );
    assert_eq!(
        profiles.watch_for(Some(&river)).get(&second).unwrap().pos,
        45000
    );
    assert!(profiles.watch_for(None).get(&first).is_none());
}

/// The film's strip is made with each picture's time (`MCT2`); apps that ask for `v=2` get
/// it, the rest the same pictures as `MCT1`.
#[test]
fn scrub_strips_carry_their_times_to_apps_that_ask() {
    let _one_at_a_time = util::ffmpeg_lock();
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("no ffmpeg: skipped");
        return;
    }
    let (_lib, core, http) = setup(|_| {});
    let id = film_id();
    let a = http.addr();
    let path = format!("/api/v1/thumbs/{id}");
    assert!(core.app().generate_thumbs_v2(&|| false) >= 1);
    let v2 = get(a, &format!("{path}?v=2"), Some(KEY));
    assert_eq!(v2.status, 200);
    let s = server::pictures::strip::decode(&v2.body).expect("a strip");
    let pts = s.pts_us.clone().expect("MCT2, with times");
    // clip.mkv (20.005 s) has a keyframe every 2 s from 5 ms: nearest 0, 10 and 20 s.
    assert_eq!(pts, vec![5_000, 10_005_000, 18_005_000]);
    let v1 = get(a, &path, Some(KEY));
    assert_eq!(v1.status, 200);
    assert_eq!(v1.body, server::pictures::strip::as_mct1(&v2.body).unwrap());
    assert_eq!(&v1.body[..4], b"MCT1");
}

#[test]
fn the_next_episode_prefetch_rule_is_scored_in_shadow_only() {
    let (_lib, core, http) = setup(|_| {});
    let a = http.addr();
    let report = |id: &str, pos: i64, seq: i64| {
        let body =
            format!(r#"{{"id":"{id}","pos":{pos},"dur":1500000,"session":"s-{id}","seq":{seq}}}"#);
        assert_eq!(
            post_json(a, "/api/v1/progress", Some(KEY), &body).status,
            200
        );
    };
    let (e1, e2) = (path_id(EP1), path_id(EP2));
    report(&e1, 0, 1);
    report(&e1, 1_440_000, 2);
    report(&e2, 0, 1);
    // A film is never an episode: nothing to predict.
    report(&film_id(), 1_440_000, 1);
    core.app().telemetry.flush();
    let h = core.app().telemetry.health();
    let p = h.get("shadow_prefetch").unwrap();
    assert_eq!(
        (p.n("predicted"), p.n("hit"), p.n("continued")),
        (1.0, 1.0, 1.0),
        "{}",
        p.to_json()
    );
}
