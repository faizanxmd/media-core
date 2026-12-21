//! The apps' API over HTTP: keys, the home-network gate, `prove`, the item JSON, progress,
//! files with byte ranges, discovery, and item ids on `core://`.

use crate::util;

use core_engine::api::{open_route, ROUTES};
use core_engine::catalog::path_id;
use core_engine::hash::{hex, hmac_sha256};
use core_engine::{Config, Handle, Server};
use std::time::Duration;
use util::*;

const KEY: &str = "mc_made-up-test-key-0001";
const EP1: &str = "TV Shows/A Show/Season 01/A Show - S01E01.mkv";
const EP2: &str = "TV Shows/A Show/Season 01/A Show - S01E02.mkv";

/// A library with one film (a real clip), a two-episode show, a subtitle and a cached image,
/// and a state folder pairing the device `KEY`.
fn setup(f: impl FnOnce(&mut Config)) -> (Library, Handle, core_engine::http::HttpHandle) {
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    lib.add("clip.mkv", EP1);
    lib.add("clip.mp4", EP2);
    touch(
        &lib.root,
        "Movies/A Film (2024)/A Film (2024).en.srt",
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    );
    let state = lib.dir.join("state");
    pair_device(&state, KEY, "tv");
    touch(&state, "tmdb/img/w500_abcdef.jpg", b"\xff\xd8jpeg");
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

#[test]
fn every_protected_route_needs_a_key() {
    let (_lib, _core, http) = setup(|_| {});
    let a = http.addr();
    for (method, pattern) in ROUTES {
        let path = pattern
            .replace("{id}", &film_id())
            .replace("{n}", "0")
            .replace("{size}", "w500")
            .replace("{file}", "abcdef.jpg")
            .replace("{code}", "ABCDEF")
            .replace("{action}", "pause");
        if open_route(&path) {
            continue;
        }
        for key in [None, Some("mc_wrong"), Some("not-a-key")] {
            let r = if *method == "POST" {
                post_json(a, &path, key, "{}")
            } else {
                get(a, &path, key)
            };
            assert_eq!(r.status, 401, "{method} {path} with {key:?}");
            assert_eq!(r.json().s("error"), "pair");
        }
    }
    // Unknown paths under /api/ are behind the key too.
    assert_eq!(get(a, "/api/v1/nothing", None).status, 401);
    assert_eq!(get(a, "/api/v1/nothing", Some(KEY)).status, 404);
    // And with the key, every route answers.
    let me = get(a, "/api/v1/me", Some(KEY)).json();
    assert_eq!(
        (me.s("id"), me.s("name"), me.s("kind"), me.s("role")),
        ("d_test1", "Living room TV", "tv", "player")
    );
    // A device paired after start is let in at once (devices.json read again on change).
    let (_lib2, _core2, http2) = setup(|_| {});
    let state = _lib2.dir.join("state");
    assert_eq!(
        get(http2.addr(), "/api/v1/me", Some("mc_second-key")).status,
        401
    );
    std::thread::sleep(Duration::from_millis(20));
    pair_device(&state, "mc_second-key", "phone");
    assert_eq!(
        get(http2.addr(), "/api/v1/me", Some("mc_second-key")).status,
        200
    );
    assert_eq!(
        get(http2.addr(), "/api/v1/me", Some(KEY)).status,
        401,
        "revoked"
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

#[test]
fn the_gate_refuses_names_from_outside() {
    let (_lib, _core, http) = setup(|_| {});
    let a = http.addr();
    let r = request(
        a,
        "GET",
        "/api/v1/hello",
        &[("Host", "media.example.com:8790")],
        b"",
    );
    assert_eq!(r.status, 421);
    for host in ["media.local:8790", "mediabox", "10.0.0.2:8790"] {
        let r = request(a, "GET", "/api/v1/hello", &[("Host", host)], b"");
        assert_eq!(r.status, 200, "{host}");
    }
}

#[test]
fn hello_and_prove() {
    let (_lib, core, http) = setup(|_| {});
    let a = http.addr();
    let h = get(a, "/api/v1/hello", None).json();
    assert_eq!(h.s("name"), "Test Library");
    assert_eq!(h.n("api"), 1.0);
    assert_eq!(h.n("core_port") as u16, core.addr().port());
    assert_eq!(h.get("pair").and_then(|p| p.bool()), Some(true));
    assert!(h.get("lan").is_some());

    // The app checks the server knows its key's hash, without sending the key.
    let hash = core_engine::auth::hash_token(KEY);
    let nonce = "0123456789abcdef-nonce";
    let r = get(
        a,
        &format!("/api/v1/prove?k={}&n={nonce}", &hash[..16]),
        None,
    );
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json().s("mac"),
        hex(&hmac_sha256(hash.as_bytes(), nonce.as_bytes()))
    );
    let r = get(
        a,
        &format!("/api/v1/prove?k=ffffffffffffffff&n={nonce}"),
        None,
    );
    assert_eq!(r.status, 404);
    assert_eq!(get(a, "/api/v1/prove?k=abc&n=short", None).status, 400);
}

#[test]
fn library_lists_and_items_as_the_apps_read_them() {
    let (_lib, _core, http) = setup(|_| {});
    let a = http.addr();
    let movies = get(a, "/api/v1/movies", Some(KEY)).json();
    let items = movies.get("items").unwrap().arr();
    assert_eq!(items.len(), 1);
    let m = &items[0];
    assert_eq!(
        (m.s("id"), m.s("type"), m.s("title"), m.n("year")),
        (film_id().as_str(), "movie", "A Film", 2024.0)
    );
    assert_eq!(m.get("subs").unwrap().arr()[0].s("label"), "English");
    assert!(m.get("watch").is_none());

    let shows = get(a, "/api/v1/shows", Some(KEY)).json();
    let s = &shows.get("items").unwrap().arr()[0];
    assert_eq!(
        (s.s("type"), s.n("count"), s.n("unseen")),
        ("show", 2.0, 2.0)
    );
    assert!(s.get("seasons").is_none(), "lists are shallow");

    // A show's page: its seasons, their episodes, and what Play starts.
    let page = get(
        a,
        &format!("/api/v1/item/{}", path_id("TV Shows/A Show")),
        Some(KEY),
    )
    .json();
    let seasons = page.get("item").unwrap().get("seasons").unwrap().arr();
    let eps = seasons[0].get("episodes").unwrap().arr();
    assert_eq!(eps.len(), 2);
    assert_eq!(eps[0].s("id"), path_id(EP1));
    assert_eq!(page.get("up_next").unwrap().s("id"), path_id(EP1));
    // An episode's page names the next one.
    let ep = get(a, &format!("/api/v1/item/{}", path_id(EP1)), Some(KEY)).json();
    assert_eq!(ep.get("next").unwrap().s("id"), path_id(EP2));
    assert_eq!(ep.get("item").unwrap().n("episode"), 1.0);

    let r = get(a, "/api/v1/item/000000000000", Some(KEY));
    assert_eq!(r.status, 404);
    assert_eq!(r.json().s("error"), "not in the library (rescanned?)");

    let found = get(a, "/api/v1/search?q=a+film", Some(KEY)).json();
    assert_eq!(found.get("items").unwrap().arr().len(), 1);
    let none = get(a, "/api/v1/search?q=nothing", Some(KEY)).json();
    assert!(none.get("items").unwrap().arr().is_empty());

    let home = get(a, "/api/v1/home", Some(KEY)).json();
    for k in ["continue", "recent", "movies", "shows", "downloading"] {
        assert!(home.get(k).is_some(), "{k}");
    }
    assert_eq!(home.get("recent").unwrap().arr().len(), 2);
}

#[test]
fn progress_and_watched() {
    let (lib, core, http) = setup(|_| {});
    let a = http.addr();
    let id = film_id();
    let body = format!(r#"{{"id":"{id}","pos":120000,"dur":19000000}}"#);
    let s = post_json(a, "/api/v1/progress", Some(KEY), &body).json();
    assert_eq!(
        (s.n("pos"), s.get("watched").unwrap().bool()),
        (120000.0, Some(false))
    );
    let home = get(a, "/api/v1/home", Some(KEY)).json();
    let cont = home.get("continue").unwrap().arr();
    assert_eq!(cont[0].s("id"), id);
    assert_eq!(cont[0].get("watch").unwrap().n("pos"), 120000.0);

    // Not JSON, not an item, not a film.
    let r = request(
        a,
        "POST",
        "/api/v1/progress",
        &[
            ("Authorization", &format!("Bearer {KEY}")),
            ("Content-Type", "text/plain"),
        ],
        body.as_bytes(),
    );
    assert_eq!(r.status, 415);
    assert_eq!(
        post_json(a, "/api/v1/progress", Some(KEY), "{oops").status,
        400
    );
    let r = post_json(
        a,
        "/api/v1/progress",
        Some(KEY),
        r#"{"id":"000000000000","pos":1}"#,
    );
    assert_eq!(
        (r.status, r.json().s("error").to_string()),
        (404, "unknown item".into())
    );
    let show = path_id("TV Shows/A Show");
    let r = post_json(
        a,
        "/api/v1/progress",
        Some(KEY),
        &format!(r#"{{"id":"{show}","pos":1}}"#),
    );
    assert_eq!(r.status, 404);
    assert_eq!(get(a, "/api/v1/progress", Some(KEY)).status, 405);

    // A whole show marked watched: every episode, and the show has none unseen.
    let r = post_json(
        a,
        "/api/v1/watched",
        Some(KEY),
        &format!(r#"{{"id":"{show}","watched":true}}"#),
    );
    let v = r.json();
    assert_eq!(v.get("ok").unwrap().bool(), Some(true));
    assert!(v.get("item").unwrap().get("unseen").is_none());
    let ep = get(a, &format!("/api/v1/item/{}", path_id(EP2)), Some(KEY)).json();
    assert_eq!(
        ep.get("item")
            .unwrap()
            .get("watch")
            .unwrap()
            .get("watched")
            .unwrap()
            .bool(),
        Some(true)
    );

    // Saved in the v2 library (`<state>/v2/library.db`); the v1 `watch.json` is left alone.
    core.shutdown();
    let db = core_engine::library::Library::open(&lib.dir.join("state/v2")).unwrap();
    let saved = db.v1_watch_states("default").unwrap();
    let of = |v1: &str| saved.iter().find(|(i, _)| i == v1).map(|(_, s)| *s);
    assert_eq!(of(&id).map(|s| s.pos), Some(120000));
    assert_eq!(of(&path_id(EP1)).map(|s| s.watched), Some(true));
    assert!(!lib.dir.join("state/watch.json").exists());
}

#[test]
fn files_with_byte_ranges() {
    let (lib, _core, http) = setup(|_| {});
    let a = http.addr();
    let k = format!("Bearer {KEY}");
    let auth = ("Authorization", k.as_str());
    let whole = std::fs::read(lib.root.join(FILM)).unwrap();
    let id = film_id();

    let r = request(a, "GET", &format!("/api/v1/stream/{id}"), &[auth], b"");
    assert_eq!((r.status, r.body.len()), (200, whole.len()));
    assert_eq!(r.header("content-type"), Some("video/x-matroska"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert!(r.body == whole);

    let r = request(
        a,
        "GET",
        &format!("/api/v1/stream/{id}"),
        &[auth, ("Range", "bytes=100-199")],
        b"",
    );
    assert_eq!(r.status, 206);
    assert_eq!(r.body, &whole[100..200]);
    assert_eq!(
        r.header("content-range"),
        Some(format!("bytes 100-199/{}", whole.len()).as_str())
    );
    let r = request(
        a,
        "GET",
        &format!("/api/v1/stream/{id}/A%20Film.mkv"),
        &[auth, ("Range", "bytes=-10")],
        b"",
    );
    assert_eq!(r.body, &whole[whole.len() - 10..]);
    let r = request(
        a,
        "GET",
        &format!("/api/v1/stream/{id}"),
        &[auth, ("Range", "bytes=999999999-")],
        b"",
    );
    assert_eq!(r.status, 416);
    let r = request(a, "HEAD", &format!("/api/v1/stream/{id}"), &[auth], b"");
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-length"),
        Some(whole.len().to_string().as_str())
    );
    assert!(r.body.is_empty());
    assert_eq!(get(a, "/api/v1/stream/000000000000", Some(KEY)).status, 404);

    let r = get(a, &format!("/api/v1/sub/{id}/0"), Some(KEY));
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-type"),
        Some("application/x-subrip; charset=utf-8")
    );
    assert!(r.text().contains("Hello"));
    assert_eq!(
        get(a, &format!("/api/v1/sub/{id}/1"), Some(KEY)).status,
        404
    );

    let r = get(a, "/api/v1/img/w500/abcdef.jpg", Some(KEY));
    assert_eq!(
        (r.status, r.header("content-type")),
        (200, Some("image/jpeg"))
    );
    assert!(r.header("cache-control").unwrap().contains("immutable"));
    for bad in [
        "/api/v1/img/w501/abcdef.jpg",
        "/api/v1/img/w500/abc.jpg",
        "/api/v1/img/w500/..%2Fdevices.json",
        "/api/v1/img/w500/nothere.jpg",
    ] {
        assert_eq!(get(a, bad, Some(KEY)).status, 404, "{bad}");
    }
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
    let d = core_engine::discover::Discover::spawn("127.0.0.1:0".parse().unwrap(), move || {
        core_engine::api::hello(&c, at).to_json()
    })
    .unwrap();
    let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s.send_to(b"something else", d.addr()).unwrap();
    s.send_to(core_engine::discover::PROBE, d.addr()).unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = s.recv_from(&mut buf).unwrap();
    let v = core_engine::json::parse(std::str::from_utf8(&buf[..n]).unwrap()).unwrap();
    assert_eq!(v.s("name"), "Test Library");
    assert_eq!(v.n("core_port") as u16, core.addr().port());
}

/// `core://host/<item id>` plays the item's file, with the same keys as the API.
#[test]
fn core_stream_opens_items_by_id_with_device_keys() {
    use coreplayer::io::HttpOptions;
    let (_lib, core, _http) = setup(|_| {});
    let with = |key: &str| HttpOptions {
        headers: vec![("Authorization".into(), format!("Bearer {key}"))],
        ..HttpOptions::default()
    };
    let url = core.url(&film_id());
    let (_, d) = coreplayer::stream::open(&url, with(KEY)).expect("opens by id");
    assert!(d.info().duration.is_some());
    // By path, as before.
    assert!(coreplayer::stream::open(&core.url(FILM), with(KEY)).is_ok());
    // Without a known key, or for an id not in the library: refused.
    assert!(coreplayer::stream::open(&url, with("mc_wrong")).is_err());
    assert!(coreplayer::stream::open(&url, HttpOptions::default()).is_err());
    assert!(coreplayer::stream::open(&core.url("000000000000"), with(KEY)).is_err());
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

/// Every non-open `/api/*` route outside `/api/v1/*` requires an admin key (403 for a player key).
#[test]
fn every_admin_route_rejects_player_key() {
    let (_lib, _core, http) = setup(|_| {});
    let a = http.addr();
    for (method, pattern) in ROUTES {
        let path = pattern
            .replace("{id}", &film_id())
            .replace("{n}", "0")
            .replace("{size}", "w500")
            .replace("{file}", "abcdef.jpg")
            .replace("{code}", "ABCDEF")
            .replace("{action}", "pause");
        if open_route(&path) || path.starts_with("/api/v1/") {
            continue;
        }
        let r = if *method == "POST" {
            post_json(a, &path, Some(KEY), "{}")
        } else {
            get(a, &path, Some(KEY))
        };
        assert_eq!(r.status, 403, "{method} {path} must reject player key");
        assert_eq!(r.json().s("error"), "admin", "{method} {path}");
    }
}

/// Every `["api", ...]` match arm in `api::handle()` must be registered in `api::ROUTES`,
/// so no route can silently bypass the auth and admin-role checks above.
#[test]
fn every_handled_api_route_is_in_routes_table() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/api.rs"))
        .expect("read src/api.rs");
    let start = src
        .find("match parts[..]")
        .expect("match parts[..] in api.rs");
    let body = &src[start..];
    let end = body.find("\n    }\n").expect("end of match parts[..]");
    let match_block = &body[..end];

    let registered: std::collections::HashSet<&str> = ROUTES.iter().map(|(_, p)| *p).collect();
    for line in match_block.lines() {
        let t = line.trim();
        if !t.starts_with("[\"api\",") || !t.contains("=>") {
            continue;
        }
        let pat = t
            .split("=>")
            .next()
            .unwrap()
            .split('|')
            .next()
            .unwrap()
            .trim();
        let inner = pat.trim_start_matches('[').trim_end_matches(']');
        let mut segs = Vec::new();
        for seg in inner.split(',') {
            let s = seg.trim();
            if let Some(lit) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
                segs.push(lit.to_string());
            } else {
                segs.push(format!("{{{s}}}"));
            }
        }
        let route = format!("/{}", segs.join("/"));
        assert!(
            registered.contains(route.as_str()),
            "handled route `{route}` is missing from api::ROUTES"
        );
    }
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
/// it, the rest the same pictures as `MCT1`. A strip made before (`MCT1`) is made again once.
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
    let (lib, core, http) = setup(|_| {});
    let id = film_id();
    let strip = lib.dir.join(format!("state/thumbs/{id}.bin"));
    // A strip from before: one picture, no times.
    std::fs::create_dir_all(strip.parent().unwrap()).unwrap();
    let old = core_engine::thumbs::encode_mct1(10, &[vec![0xFF, 0xD8, 0xFF, 0xD9]]);
    std::fs::write(&strip, &old).unwrap();
    let a = http.addr();
    let path = format!("/api/v1/thumbs/{id}");
    assert_eq!(get(a, &path, Some(KEY)).body, old);

    assert!(core.app().generate_thumbs() >= 1);
    let v2 = get(a, &format!("{path}?v=2"), Some(KEY));
    assert_eq!(v2.status, 200);
    let s = core_engine::thumbs::decode(&v2.body).expect("a strip");
    let pts = s.pts_us.clone().expect("MCT2, with times");
    // clip.mkv (20.005 s) has a keyframe every 2 s from 5 ms: nearest 0, 10 and 20 s.
    assert_eq!(pts, vec![5_000, 10_005_000, 18_005_000]);
    let v1 = get(a, &path, Some(KEY));
    assert_eq!(v1.status, 200);
    assert_eq!(v1.body, core_engine::thumbs::as_mct1(&v2.body).unwrap());
    assert_eq!(&v1.body[..4], b"MCT1");
    // Made once: the next pass leaves it alone.
    let before = std::fs::read(&strip).unwrap();
    core.app().generate_thumbs();
    assert_eq!(std::fs::read(&strip).unwrap(), before);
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
