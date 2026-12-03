//! Phase 3A integration tests:
//! - Auto `mediainfo` probed directly via `coreplayer` (no `ffprobe`) and cached to disk
//! - Full device pairing, setup claim, session cookies, role enforcement and revocation
//! - Live TMDB metadata sync and on-demand image caching against a local mock server

mod util;

use core_engine::http::Http;
use core_engine::json::{self, Value};
use core_engine::{Config, Server};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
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

fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let (st, _, body) = raw_request(addr, "GET", path, "", headers);
    (st, body)
}

fn post(addr: SocketAddr, path: &str, body: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let (st, _, out) = raw_request(addr, "POST", path, body, headers);
    (st, out)
}

#[test]
fn auto_mediainfo_probes_real_mkv_and_caches_to_state() {
    let dir = TempDir::new("p3a-mi");
    let lib = dir.path().join("lib");
    let state = dir.path().join("state");
    let movie_dir = lib.join("Movies/Clip (2024)");
    std::fs::create_dir_all(&movie_dir).unwrap();
    std::fs::copy(data("clip.mkv"), movie_dir.join("Clip (2024).mkv")).unwrap();

    let mut cfg = Config::new(&lib);
    cfg.state = Some(state.clone());
    cfg.open = true;
    let srv = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = Http::bind("127.0.0.1:0", srv.clone()).unwrap().spawn();

    let (st, body) = get(http.addr(), "/api/v1/movies", &[]);
    assert_eq!(st, 200);
    let v = json::parse(&body).unwrap();
    let items = v.get("items").unwrap().arr();
    assert_eq!(items.len(), 1);
    let info = items[0]
        .get("info")
        .expect("fresh MKV should be auto-probed without ffprobe");
    assert_eq!(info.s("container"), "mkv");
    assert!(info.n("w") > 0.0 && info.n("h") > 0.0);
    assert!(info.n("dur") > 0.0);
    assert!(!info.s("vcodec").is_empty());

    // Persisted to <state>/mediainfo.json for fast subsequent restarts.
    let cached = std::fs::read_to_string(state.join("mediainfo.json")).unwrap();
    let parsed = json::parse(&cached).unwrap();
    assert!(!parsed.members().is_empty());

    http.shutdown();
    srv.shutdown();
}

#[test]
fn setup_claim_pairing_roles_cookies_and_revocation() {
    let dir = TempDir::new("p3a-pair");
    let lib = dir.path().join("lib");
    let state = dir.path().join("state");
    std::fs::create_dir_all(lib.join("Movies")).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let mut cfg = Config::new(&lib);
    cfg.state = Some(state.clone());
    let srv = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = Http::bind("127.0.0.1:0", srv.clone()).unwrap().spawn();

    // 1. Unclaimed initially.
    let (st, body) = get(http.addr(), "/api/setup/state", &[]);
    assert_eq!(st, 200);
    assert_eq!(
        json::parse(&body)
            .unwrap()
            .get("claimed")
            .and_then(Value::bool),
        Some(false)
    );

    // 2. Generate setup code; wrong code fails; right code claims first admin.
    let code = srv.app().pairing.generate_setup_code().unwrap();
    let (st, _) = post(
        http.addr(),
        "/api/setup/claim",
        r#"{"code":"WRONG-CODE","name":"Owner"}"#,
        &[],
    );
    assert_eq!(st, 403);

    let (st, hdrs, body) = raw_request(
        http.addr(),
        "POST",
        "/api/setup/claim",
        &format!(r#"{{"code":"{code}","name":"Owner"}}"#),
        &[],
    );
    assert_eq!(st, 200);
    assert!(
        hdrs.iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.contains("mc_session=mc_")),
        "setup claim must set session cookie: {hdrs:?}"
    );
    let claim = json::parse(&body).unwrap();
    let admin_tok = claim.s("token").to_string();
    assert!(admin_tok.starts_with("mc_"));

    // Claiming again returns 409.
    let (st, _) = post(
        http.addr(),
        "/api/setup/claim",
        &format!(r#"{{"code":"{code}","name":"Other"}}"#),
        &[],
    );
    assert_eq!(st, 409);

    // 3. TV pairs via start -> poll(pending) -> admin approves -> poll(approved, token).
    let (st, body) = post(
        http.addr(),
        "/api/v1/pair/start",
        r#"{"kind":"tv","name":"Living Room TV"}"#,
        &[],
    );
    assert_eq!(st, 200);
    let started = json::parse(&body).unwrap();
    let tv_code = started.s("code").to_string();
    let tv_poll = started.s("poll").to_string();
    assert_eq!(tv_code.len(), 7); // XXX-XXX

    let (st, body) = post(
        http.addr(),
        "/api/v1/pair/poll",
        &format!(r#"{{"poll":"{tv_poll}"}}"#),
        &[],
    );
    assert_eq!(st, 200);
    assert_eq!(json::parse(&body).unwrap().s("state"), "pending");

    // Admin sees waiting device in GET /api/devices and approves as player.
    let admin_auth = format!("Bearer {admin_tok}");
    let (st, body) = get(
        http.addr(),
        "/api/devices",
        &[("Authorization", &admin_auth)],
    );
    assert_eq!(st, 200);
    let list = json::parse(&body).unwrap();
    assert_eq!(list.get("waiting").unwrap().arr().len(), 1);

    let (st, _) = post(
        http.addr(),
        "/api/pair/approve",
        &format!(r#"{{"code":"{tv_code}","role":"player"}}"#),
        &[("Authorization", &admin_auth)],
    );
    assert_eq!(st, 200);

    // TV collects its token once; a second poll returns 404 expired.
    let (st, body) = post(
        http.addr(),
        "/api/v1/pair/poll",
        &format!(r#"{{"poll":"{tv_poll}"}}"#),
        &[],
    );
    assert_eq!(st, 200);
    let polled = json::parse(&body).unwrap();
    assert_eq!(polled.s("state"), "approved");
    let tv_tok = polled.s("token").to_string();
    assert!(tv_tok.starts_with("mc_"));

    let (st, _) = post(
        http.addr(),
        "/api/v1/pair/poll",
        &format!(r#"{{"poll":"{tv_poll}"}}"#),
        &[],
    );
    assert_eq!(st, 404);

    // 4. TV can access player routes, is refused on admin routes (403).
    let tv_auth = format!("Bearer {tv_tok}");
    let (st, _) = get(
        http.addr(),
        "/api/v1/movies",
        &[("Authorization", &tv_auth)],
    );
    assert_eq!(st, 200);
    let (st, _) = get(http.addr(), "/api/devices", &[("Authorization", &tv_auth)]);
    assert_eq!(st, 403);

    // 5. Web browser pairs and receives HttpOnly cookie instead of JSON token.
    let (st, body) = post(
        http.addr(),
        "/api/v1/pair/start",
        r#"{"kind":"web","name":"Laptop"}"#,
        &[],
    );
    assert_eq!(st, 200);
    let web_start = json::parse(&body).unwrap();
    let web_code = web_start.s("code").to_string();
    let web_poll = web_start.s("poll").to_string();
    let (st, _) = post(
        http.addr(),
        "/api/pair/approve",
        &format!(r#"{{"code":"{web_code}","role":"admin"}}"#),
        &[("Authorization", &admin_auth)],
    );
    assert_eq!(st, 200);
    let (st, hdrs, body) = raw_request(
        http.addr(),
        "POST",
        "/api/v1/pair/poll",
        &format!(r#"{{"poll":"{web_poll}"}}"#),
        &[],
    );
    assert_eq!(st, 200);
    assert!(json::parse(&body).unwrap().get("token").is_none());
    let cookie = hdrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.split(';').next().unwrap().to_string())
        .expect("web poll sets mc_session cookie");
    let (st, _) = get(http.addr(), "/api/devices", &[("Cookie", &cookie)]);
    assert_eq!(st, 200);

    // 6. Admin revokes TV -> TV token immediately fails with 401.
    let (st, body) = get(
        http.addr(),
        "/api/devices",
        &[("Authorization", &admin_auth)],
    );
    assert_eq!(st, 200);
    let tv_id = json::parse(&body)
        .unwrap()
        .get("devices")
        .unwrap()
        .arr()
        .iter()
        .find(|d| d.s("name") == "Living Room TV")
        .unwrap()
        .s("id")
        .to_string();
    let (st, _) = post(
        http.addr(),
        &format!("/api/devices/{tv_id}/revoke"),
        "{}",
        &[("Authorization", &admin_auth)],
    );
    assert_eq!(st, 200);
    let (st, _) = get(
        http.addr(),
        "/api/v1/movies",
        &[("Authorization", &tv_auth)],
    );
    assert_eq!(st, 401);

    http.shutdown();
    srv.shutdown();
}

#[test]
fn tmdb_live_sync_and_on_demand_image_cache() {
    // Minimal offline mock TMDB API + image server.
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_addr = ln.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let mock_thread = std::thread::spawn(move || {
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
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" || l == "\n" {
                    break;
                }
            }
            let (ct, body): (&str, Vec<u8>) = if path.starts_with("/3/search/movie") {
                (
                    "application/json",
                    br#"{"results":[{"id":329865}]}"#.to_vec(),
                )
            } else if path.starts_with("/3/movie/329865") {
                (
                    "application/json",
                    br#"{"title":"Arrival","release_date":"2016-11-11","overview":"Linguist meets visitors.","tagline":"Why are they here","poster_path":"/poster123.jpg","backdrop_path":"/back123.jpg","vote_average":7.6,"runtime":116,"genres":[{"name":"Sci-Fi"}],"production_companies":[{"name":"Paramount"}],"images":{"logos":[{"iso_639_1":"en","file_path":"/logo123.png"}]},"credits":{"cast":[{"name":"Amy Adams","character":"Louise","profile_path":"/amy.jpg"}],"crew":[{"job":"Director","name":"Denis Villeneuve"}]},"release_dates":{"results":[{"iso_3166_1":"US","release_dates":[{"certification":"PG-13"}]}]}}"#.to_vec(),
                )
            } else if path.starts_with("/3/search/tv") {
                (
                    "application/json",
                    br#"{"results":[{"id":70523}]}"#.to_vec(),
                )
            } else if path.starts_with("/3/tv/70523/season/1") {
                (
                    "application/json",
                    br#"{"name":"Season 1","poster_path":"/s1poster.jpg","episodes":[{"episode_number":1,"name":"Secrets","overview":"A child vanishes.","still_path":"/ep1.jpg","runtime":52,"vote_average":8.2}]}"#.to_vec(),
                )
            } else if path.starts_with("/3/tv/70523") {
                (
                    "application/json",
                    br#"{"name":"Dark","first_air_date":"2017-12-01","overview":"Time loop in Winden.","poster_path":"/dark.jpg","backdrop_path":"/darkbg.jpg","vote_average":8.4,"status":"Ended","genres":[{"name":"Mystery"}],"created_by":[{"name":"Baran bo Odar"}],"networks":[{"name":"Netflix"}]}"#.to_vec(),
                )
            } else if path == "/img/w500/poster123.jpg" {
                ("image/jpeg", b"FAKE_JPEG_BYTES_12345".to_vec())
            } else {
                ("text/plain", b"not found".to_vec())
            };
            let status = if body == b"not found" {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.write_all(&body);
        }
    });

    let dir = TempDir::new("p3a-tmdb");
    let lib = dir.path().join("lib");
    let state = dir.path().join("state");
    std::fs::create_dir_all(lib.join("Movies/Arrival (2016)")).unwrap();
    std::fs::write(
        lib.join("Movies/Arrival (2016)/Arrival (2016).mkv"),
        b"fake",
    )
    .unwrap();
    std::fs::create_dir_all(lib.join("TV Shows/Dark/Season 01")).unwrap();
    std::fs::write(
        lib.join("TV Shows/Dark/Season 01/Dark - S01E01.mkv"),
        b"fake",
    )
    .unwrap();

    let mut cfg = Config::new(&lib);
    cfg.state = Some(state.clone());
    cfg.open = true;
    cfg.tmdb_key = Some("testkey123".into());
    cfg.tmdb_api_base = Some(format!("http://{mock_addr}/3"));
    cfg.tmdb_img_base = Some(format!("http://{mock_addr}/img"));

    let srv = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = Http::bind("127.0.0.1:0", srv.clone()).unwrap().spawn();

    let (st, body) = post(http.addr(), "/api/tmdb/sync", "{}", &[]);
    assert_eq!(st, 200);
    assert!(json::parse(&body).unwrap().n("updated") >= 4.0);

    // Movie metadata is attached.
    let (st, body) = get(http.addr(), "/api/v1/movies", &[]);
    assert_eq!(st, 200);
    let movies = json::parse(&body).unwrap();
    let arr = &movies.get("items").unwrap().arr()[0];
    let meta = arr.get("meta").expect("TMDB meta attached to movie");
    assert_eq!(meta.s("poster"), "/poster123.jpg");
    assert_eq!(meta.s("overview"), "Linguist meets visitors.");
    assert_eq!(meta.s("cert"), "PG-13");

    // Episode title was enriched from TMDB season metadata.
    let (st, body) = get(http.addr(), "/api/v1/shows", &[]);
    assert_eq!(st, 200);
    let show_id = json::parse(&body).unwrap().get("items").unwrap().arr()[0]
        .s("id")
        .to_string();
    let (st, body) = get(http.addr(), &format!("/api/v1/item/{show_id}"), &[]);
    assert_eq!(st, 200);
    let show = json::parse(&body).unwrap();
    let show_item = show.get("item").unwrap();
    let ep = &show_item.get("seasons").unwrap().arr()[0]
        .get("episodes")
        .unwrap()
        .arr()[0];
    assert_eq!(ep.s("title"), "Secrets");

    // On-demand image fetch & cache.
    let (st, body) = get(http.addr(), "/api/v1/img/w500/poster123.jpg", &[]);
    assert_eq!(st, 200);
    assert_eq!(body, "FAKE_JPEG_BYTES_12345");
    assert!(state.join("tmdb/img/w500_poster123.jpg").is_file());

    stop.store(true, Ordering::Relaxed);
    let _ = mock_thread.join();
    http.shutdown();
    srv.shutdown();
}

/// Minimal raw HTTP/1.1 request helper that also returns response headers (for Set-Cookie checks).
fn raw_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> (u16, Vec<(String, String)>, String) {
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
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
    let mut hdrs = Vec::new();
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).unwrap() == 0 || l == "\r\n" || l == "\n" {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            hdrs.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut r, &mut out).unwrap();
    (status, hdrs, out)
}
