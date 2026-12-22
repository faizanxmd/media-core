//! The web manager's release tools: finding releases for a title, ranking and filtering
//! them against saved preferences, a short reason, reading a written instruction (with
//! and without the AI), title details from TMDB, and removing one server copy safely.
//! TMDB, the release index, TorBox and DeepSeek are stand-ins on loopback.

use crate::util;

use server::json::Value;
use server::Config;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use util::*;

const PLAYER: &str = "mc_made-up-player-key-0011";
const ADMIN: &str = "mc_made-up-admin-key-0012";

pub type Answer = dyn Fn(&str, &str, &str) -> Option<String> + Send + Sync;

/// A stand-in server: `answer(method, path, body)` gives a 200 body or `None` (404).
/// Every request is recorded as `METHOD path body`.
pub struct Fake {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Fake {
    pub fn start(answer: Arc<Answer>) -> Fake {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop_bg, seen_bg) = (stop.clone(), seen.clone());
        std::thread::spawn(move || {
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
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut len = 0usize;
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                    if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).to_string();
                seen_bg
                    .lock()
                    .unwrap()
                    .push(format!("{method} {path} {body}"));
                let (status, out) = match answer(&method, &path, &body) {
                    Some(b) => ("200 OK", b),
                    None => ("404 Not Found", "{}".to_string()),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        Fake { addr, seen, stop }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

const H_REMUX: &str = "1111111111111111111111111111111111111111";
pub const H_IMAX: &str = "2222222222222222222222222222222222222222";
pub const H_1080: &str = "3333333333333333333333333333333333333333";
pub const H_FRENCH: &str = "4444444444444444444444444444444444444444";

pub fn tmdb(_: &str, path: &str, _: &str) -> Option<String> {
    let p = path.split('?').next().unwrap_or("");
    let body = match p {
        "/3/search/multi" if path.contains("query=Arrival") => {
            r#"{"results":[{"id":329865,"media_type":"movie","title":"Arrival","release_date":"2016-11-11"},{"id":99,"media_type":"person","name":"Someone"},{"id":70523,"media_type":"tv","name":"Dark","first_air_date":"2017-12-01"}]}"#
        }
        "/3/search/movie" if path.contains("query=Arrival") => {
            r#"{"results":[{"id":329865,"title":"Arrival","release_date":"2016-11-11"}]}"#
        }
        "/3/search/tv" if path.contains("query=Dark") => {
            r#"{"results":[{"id":70523,"name":"Dark","first_air_date":"2017-12-01"}]}"#
        }
        "/3/movie/329865" => {
            r#"{"id":329865,"title":"Arrival","release_date":"2016-11-11","overview":"Linguist meets visitors.","poster_path":"/arr.jpg","runtime":116,"original_language":"en","genres":[{"name":"Drama"}],"credits":{"cast":[{"name":"Made Up Actor","character":"Linguist"}],"crew":[{"name":"Made Up Director","job":"Director"}]},"external_ids":{"imdb_id":"tt2543164"}}"#
        }
        "/3/tv/70523" => {
            r#"{"id":70523,"name":"Dark","first_air_date":"2017-12-01","original_language":"de","episode_run_time":[60],"seasons":[{"season_number":0,"episode_count":4},{"season_number":1,"episode_count":10,"name":"Season 1"},{"season_number":2,"episode_count":8,"name":"Season 2"}],"external_ids":{"imdb_id":"tt5753856"}}"#
        }
        _ => return None,
    };
    Some(body.to_string())
}

fn stream(name: &str, title: &str, hash: &str) -> String {
    format!(
        r#"{{"name":"Torrentio\n{name}","title":"{title}","infoHash":"{hash}","behaviorHints":{{"filename":"{}.mkv"}}}}"#,
        title.split("\\n").next().unwrap_or(title)
    )
}

pub fn torrentio(_: &str, path: &str, _: &str) -> Option<String> {
    if !path.starts_with("/stream/movie/tt2543164.json") {
        return None;
    }
    let list = [
        stream(
            "4k DV",
            "Arrival.2016.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos.7.1-GRP\\n\u{1F464} 40 \u{1F4BE} 78.0 GB",
            H_REMUX,
        ),
        stream(
            "4k DV",
            "Arrival.2016.IMAX.2160p.WEB-DL.DV.DDP5.1.Atmos-GRP\\n\u{1F464} 90 \u{1F4BE} 21.0 GB",
            H_IMAX,
        ),
        stream(
            "1080p",
            "Arrival.2016.1080p.WEB-DL.DDP5.1-GRP\\n\u{1F464} 300 \u{1F4BE} 7.5 GB",
            H_1080,
        ),
        stream(
            "4k HDR",
            "Arrival.2016.FRENCH.2160p.WEB-DL.HDR.DDP5.1-GRP\\n\u{1F464} 12 \u{1F4BE} 19.0 GB",
            H_FRENCH,
        ),
    ];
    Some(format!(r#"{{"streams":[{}]}}"#, list.join(",")))
}

fn torbox(_: &str, path: &str, _: &str) -> Option<String> {
    if path.starts_with("/v1/api/torrents/checkcached") {
        return Some(format!(
            r#"{{"success":true,"data":[{{"hash":"{H_IMAX}"}},{{"hash":"{H_1080}"}},{{"hash":"{H_FRENCH}"}}]}}"#
        ));
    }
    if path.starts_with("/v1/api/torrents/mylist") {
        return Some(r#"{"success":true,"data":[]}"#.into());
    }
    None
}

/// DeepSeek answering with a sensible reading plus things that must be dropped: an unknown
/// key, an unknown value and a long "unsupported" phrase.
pub fn deepseek(_: &str, path: &str, input: &str) -> Option<String> {
    if path != "/chat" {
        return None;
    }
    let content = r#"{"framing":{"value":"imax","required":false},"language":{"value":"english","required":true},"mastering":{"value":"best"},"hdr":{"value":"super-hdr","required":true},"unsupported":["make it look like the cinema I went to in 2016, the one with the very large screen downtown"]}"#;
    let content = if input.contains("two titles") {
        r#"{"titles":[{"title":"Dark","kind":"show","year":2017},{"title":"Arrival","kind":"movie","year":2016},{"title":"Dark","kind":"show","year":2017}]}"#
    } else if input.contains("arivl") {
        r#"{"titles":[{"title":"Arrival","kind":"movie","year":2016}]}"#
    } else {
        content
    };
    let mut msg = Value::obj();
    msg.push("content", content);
    let mut choice = Value::obj();
    choice.push("message", msg);
    let mut root = Value::obj();
    root.push("choices", Value::Arr(vec![choice]));
    Some(root.to_json())
}

struct Setup {
    lib: Library,
    core: server::Handle,
    http: server::doors::http::HttpHandle,
    ai: Fake,
    _fakes: Vec<Fake>,
}

fn setup_with(ai_answer: Arc<Answer>) -> Setup {
    setup_full(ai_answer, Arc::new(torbox))
}

fn setup_full(ai_answer: Arc<Answer>, torbox_answer: Arc<Answer>) -> Setup {
    let tm = Fake::start(Arc::new(tmdb));
    let ti = Fake::start(Arc::new(torrentio));
    let tb = Fake::start(torbox_answer);
    let ai = Fake::start(ai_answer);
    let lib = Library::new();
    lib.add("clip.mkv", "Movies/Arrival (2016)/Arrival (2016).mkv");
    lib.add("clip.mkv", "Movies/Sicario (2015)/Sicario (2015).mkv");
    touch(
        &lib.root,
        "Movies/Arrival (2016)/Arrival (2016).en.srt",
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    );
    let state = lib.dir.join("state");
    let (player, admin) = (
        server::doors::auth::hash_token(PLAYER),
        server::doors::auth::hash_token(ADMIN),
    );
    touch(
        &state,
        "devices.json",
        format!(
            r#"{{"v":1,"devices":[{{"id":"d_tv","name":"Living room TV","kind":"tv","role":"player","hash":"{player}","created":1,"seen":1}},{{"id":"d_admin","name":"Laptop","kind":"web","role":"admin","hash":"{admin}","created":1,"seen":1}}]}}"#
        )
        .as_bytes(),
    );
    let (t, i, b, d) = (tm.addr, ti.addr, tb.addr, ai.addr);
    let core = lib.serve_with(|c: &mut Config| {
        c.state = Some(state);
        c.tmdb_key = Some("made-up-tmdb-key".into());
        c.tmdb_api_base = Some(format!("http://{t}/3"));
        c.tmdb_img_base = Some(format!("http://{t}/img"));
        c.torbox_key = Some("made-up-torbox-key".into());
        c.torbox_api_base = Some(format!("http://{b}"));
        c.torrentio_base = Some(format!("http://{i}"));
        c.deepseek_key = Some("made-up-deepseek-key".into());
        c.deepseek_url = Some(format!("http://{d}/chat"));
    });
    let http = serve_http(&core);
    Setup {
        lib,
        core,
        http,
        ai,
        _fakes: vec![tb, tm, ti],
    }
}

fn setup() -> Setup {
    setup_with(Arc::new(deepseek))
}

fn find(a: SocketAddr, body: &str) -> Value {
    let r = post_json(a, "/api/releases/find", Some(ADMIN), body);
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

fn hash_of(found: &Value, i: usize) -> String {
    found.get("releases").unwrap().arr()[i]
        .s("hash")
        .to_string()
}

fn recommended(found: &Value) -> Option<String> {
    let i = found.get("recommended").and_then(Value::num)? as usize;
    Some(hash_of(found, i))
}

fn reason(found: &Value) -> String {
    let r = found.s("reason").to_string();
    assert!(!r.is_empty());
    assert!(r.chars().count() <= 120, "{r}");
    r
}

#[test]
fn releases_rank_by_quality_then_size_and_follow_title_requirements() {
    let s = setup();
    let a = s.http.addr();
    let movie = r#"{"kind":"movie","tmdb":329865,"key":"movie:329865","probe":false}"#;

    // No preferences: the best instantly available copy, not the larger uncached remux.
    let found = find(a, movie);
    assert_eq!(found.n("total"), 4.0);
    assert_eq!(recommended(&found).as_deref(), Some(H_IMAX));
    let why = reason(&found);
    assert!(why.contains("instant"), "{why}");

    // This title only: require English, prefer expanded IMAX.
    let saved = post_json(
        a,
        "/api/releases/prefs",
        Some(ADMIN),
        r#"{"key":"movie:329865","title":{"language":{"value":"english","required":true},"framing":{"value":"imax","required":false}}}"#,
    );
    assert_eq!(saved.status, 200, "{}", saved.text());
    let saved = saved.json();
    assert_eq!(
        saved
            .get("title")
            .unwrap()
            .get("language")
            .unwrap()
            .s("value"),
        "english"
    );
    assert!(saved
        .get("overridden")
        .unwrap()
        .arr()
        .iter()
        .any(|k| k.str() == Some("movie:329865")));
    let found = find(a, movie);
    assert_eq!(recommended(&found).as_deref(), Some(H_IMAX));
    let french = found
        .get("releases")
        .unwrap()
        .arr()
        .iter()
        .find(|r| r.s("hash") == H_FRENCH)
        .unwrap()
        .clone();
    // The French copy names only a dub: not recommended until its file is read, and last.
    assert_eq!(french.get("eligible").and_then(Value::bool), Some(false));
    assert_eq!(french.get("excluded").and_then(Value::bool), Some(false));
    assert!(french.to_json().contains("Labelled French only"));
    assert_eq!(hash_of(&found, 3), H_FRENCH);
    // IMAX is only ever "by label" without reading the file.
    let imax = &found.get("releases").unwrap().arr()[0];
    let check = imax
        .get("checks")
        .unwrap()
        .arr()
        .iter()
        .find(|c| c.s("key") == "framing")
        .unwrap()
        .clone();
    assert_eq!(check.s("state"), "labelled");
    reason(&found);

    // Unsaved requirements that nothing meets: an honest no-match, still listing releases.
    let found = find(
        a,
        r#"{"kind":"movie","tmdb":329865,"key":"movie:329865","probe":false,"prefs":{"size":{"value":"max","required":true,"param":"5"}}}"#,
    );
    assert!(found
        .get("recommended")
        .is_some_and(|v| matches!(v, Value::Null)));
    let why = reason(&found);
    assert!(why.starts_with("No release meets"), "{why}");
    assert!(why.contains("Under 5 GB"), "{why}");
    assert_eq!(found.n("total"), 4.0);

    // Back to the defaults for this title.
    let cleared = post_json(
        a,
        "/api/releases/prefs",
        Some(ADMIN),
        r#"{"key":"movie:329865","title":null}"#,
    )
    .json();
    assert!(cleared
        .get("title")
        .is_some_and(|v| matches!(v, Value::Null)));

    // Bad criteria are refused, not ignored.
    let bad = post_json(
        a,
        "/api/releases/prefs",
        Some(ADMIN),
        r#"{"defaults":{"framing":{"value":"cinema-scope-deluxe"}}}"#,
    );
    assert_eq!(bad.status, 400);
}

#[test]
fn preferences_survive_a_restart() {
    let s = setup();
    let a = s.http.addr();
    let r = post_json(
        a,
        "/api/releases/prefs",
        Some(ADMIN),
        r#"{"defaults":{"picture":{"value":"4k","required":false},"storage":"server"},"ai":false}"#,
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let state = s.lib.dir.join("state");
    drop(s.http);
    drop(s.core);
    let core = s.lib.serve_with(|c: &mut Config| c.state = Some(state));
    let http = serve_http(&core);
    let back = get(http.addr(), "/api/releases/prefs", Some(ADMIN)).json();
    let d = back.get("defaults").unwrap();
    assert_eq!(d.get("picture").unwrap().s("value"), "4k");
    assert_eq!(d.s("storage"), "server");
    assert_eq!(back.get("ai").and_then(Value::bool), Some(false));
}

#[test]
fn instructions_go_to_the_ai_alone_and_fall_back_to_basic_matching() {
    let s = setup();
    let a = s.http.addr();
    let text = "Prefer IMAX and require English audio";
    let got = post_json(
        a,
        "/api/releases/interpret",
        Some(ADMIN),
        &format!(r#"{{"text":"{text}"}}"#),
    );
    assert_eq!(got.status, 200, "{}", got.text());
    let got = got.json();
    assert_eq!(got.s("source"), "ai");
    let prefs = got.get("prefs").unwrap();
    assert_eq!(prefs.get("framing").unwrap().s("value"), "imax");
    assert_eq!(
        prefs
            .get("language")
            .unwrap()
            .get("required")
            .and_then(Value::bool),
        Some(true)
    );
    // Unknown keys and values from the model are dropped; long text is capped.
    assert!(prefs.get("mastering").is_none());
    assert!(prefs.get("hdr").is_none());
    for u in got.get("unsupported").unwrap().arr() {
        assert!(u.str().unwrap().chars().count() <= 60);
    }
    // Only the instruction went out: no library titles, keys or file names.
    let sent = s.ai.seen();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains(text));
    for private in ["Arrival", "made-up-torbox-key", "made-up-tmdb-key", ".mkv"] {
        assert!(!sent[0].contains(private), "{private} was sent");
    }

    // AI switched off: read locally, nothing sent.
    post_json(a, "/api/releases/prefs", Some(ADMIN), r#"{"ai":false}"#);
    let got = post_json(
        a,
        "/api/releases/interpret",
        Some(ADMIN),
        &format!(r#"{{"text":"{text}"}}"#),
    )
    .json();
    assert_eq!(got.s("source"), "basic");
    assert_eq!(
        got.get("prefs").unwrap().get("framing").unwrap().s("value"),
        "imax"
    );
    assert_eq!(s.ai.seen().len(), 1);
}

#[test]
fn a_failing_ai_is_named_and_basic_matching_still_works() {
    let s = setup_with(Arc::new(|_: &str, _: &str, _: &str| None));
    let got = post_json(
        s.http.addr(),
        "/api/releases/interpret",
        Some(ADMIN),
        r#"{"text":"Require 4K and Dolby Vision, under 30 GB"}"#,
    )
    .json();
    assert_eq!(got.s("source"), "basic");
    assert!(got.s("notice").contains("couldn't be reached"));
    let p = got.get("prefs").unwrap();
    assert_eq!(p.get("picture").unwrap().s("value"), "4k");
    assert_eq!(p.get("hdr").unwrap().s("value"), "dv");
    assert_eq!(p.get("size").unwrap().s("param"), "30");
}

#[test]
fn title_details_come_from_tmdb_for_titles_not_in_the_library() {
    let s = setup();
    let a = s.http.addr();
    let film = get(a, "/api/tmdb/details?kind=movie&tmdb=329865", Some(ADMIN)).json();
    assert_eq!(film.s("title"), "Arrival");
    assert_eq!(film.s("imdb"), "tt2543164");
    assert_eq!(film.s("language"), "English");
    assert_eq!(film.n("runtime"), 116.0);
    let show = get(a, "/api/tmdb/details?kind=show&tmdb=70523", Some(ADMIN)).json();
    let seasons = show.get("seasons").unwrap().arr();
    // Specials are left out.
    assert_eq!(seasons.len(), 2);
    assert_eq!(seasons[0].n("episodes"), 10.0);
    assert_eq!(
        get(a, "/api/tmdb/details?kind=movie&tmdb=1", Some(ADMIN)).status,
        502
    );
}

#[test]
fn manager_tools_are_for_admins_only() {
    let s = setup();
    let a = s.http.addr();
    for (method, path) in [
        ("GET", "/api/releases/prefs"),
        ("POST", "/api/releases/prefs"),
        ("POST", "/api/releases/interpret"),
        ("POST", "/api/releases/find"),
        ("GET", "/api/tmdb/details?kind=movie&tmdb=329865"),
        ("POST", "/api/v2/files/remove-local"),
    ] {
        let r = if method == "GET" {
            get(a, path, Some(PLAYER))
        } else {
            post_json(a, path, Some(PLAYER), "{}")
        };
        assert_eq!(r.status, 403, "{method} {path}");
    }
    assert!(s.ai.seen().is_empty());
}

fn title_named(a: SocketAddr, name: &str) -> Value {
    let lib = get(a, "/api/v2/library", Some(ADMIN)).json();
    lib.get("titles")
        .unwrap()
        .arr()
        .iter()
        .find(|t| t.s("title") == name)
        .unwrap_or_else(|| panic!("{name} not in {}", lib.to_json()))
        .clone()
}

#[test]
fn removing_a_server_copy_deletes_that_file_only_and_asks_first_when_it_is_the_last() {
    let s = setup();
    let a = s.http.addr();
    let title = title_named(a, "Arrival");
    let page = get(a, &format!("/api/v2/title/{}", title.s("id")), Some(ADMIN))
        .json()
        .get("title")
        .unwrap()
        .clone();
    let file = page.get("editions").unwrap().arr()[0]
        .get("files")
        .unwrap()
        .arr()[0]
        .clone();
    let folder = s.lib.root.join("Movies/Arrival (2016)");
    let film = folder.join("Arrival (2016).mkv");
    let other = s.lib.root.join("Movies/Sicario (2015)/Sicario (2015).mkv");

    // No cloud copy: deleting needs a second, explicit yes.
    let body = format!(r#"{{"file_id":"{}"}}"#, file.s("id"));
    let first = post_json(a, "/api/v2/files/remove-local", Some(ADMIN), &body);
    assert_eq!(first.status, 409);
    assert!(first.text().contains("only copy"));
    assert!(film.exists());

    let body = format!(r#"{{"file_id":"{}","last":true}}"#, file.s("id"));
    let done = post_json(a, "/api/v2/files/remove-local", Some(ADMIN), &body);
    assert_eq!(done.status, 200, "{}", done.text());
    assert!(!film.exists());
    // Its own subtitles go with it; other films stay.
    assert!(!folder.join("Arrival (2016).en.srt").exists());
    assert!(other.exists());

    // The title page no longer offers a server copy, and a second try says so.
    let page = get(a, &format!("/api/v2/title/{}", title.s("id")), Some(ADMIN)).json();
    assert!(!page
        .to_json()
        .contains(r#""kind":"local_permanent","available":true"#));
    assert_eq!(
        post_json(a, "/api/v2/files/remove-local", Some(ADMIN), &body).status,
        409
    );
    assert_eq!(
        post_json(
            a,
            "/api/v2/files/remove-local",
            Some(ADMIN),
            r#"{"file_id":"f_missing"}"#
        )
        .status,
        404
    );
}

#[test]
fn the_library_list_carries_quality_and_when_it_was_added() {
    let s = setup();
    let arrival = title_named(s.http.addr(), "Arrival");
    assert!(arrival.n("added_at") > 0.0);
    // The file's own details, never guessed from a name.
    assert_eq!(arrival.get("quality").unwrap().s("res"), "64p");
    assert_eq!(arrival.get("quality").unwrap().s("audio"), "DD stereo");
}

/// A file server on loopback that answers `Range` requests, as TorBox's download hosts do.
struct Files {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Files {
    fn start(body: Vec<u8>) -> Files {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        std::thread::spawn(move || {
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
                        let end = b.parse::<usize>().unwrap_or(body.len() - 1);
                        range = Some((a.parse::<usize>().unwrap(), end));
                    }
                }
                let (a, b) = range.unwrap_or((0, body.len() - 1));
                let b = b.min(body.len() - 1);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nContent-Type: video/x-matroska\r\nConnection: close\r\n\r\n",
                    body.len(),
                    b + 1 - a
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body[a..=b]);
            }
        });
        Files { addr, stop }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn probing_reads_the_few_best_instant_releases_once_and_removes_what_it_added() {
    let clip = Files::start(std::fs::read(data("clip.mkv")).unwrap());
    let cdn = format!("http://{}/dl/clip.mkv", clip.addr);
    let s = setup_full(
        Arc::new(deepseek),
        Arc::new(move |method: &str, path: &str, _: &str| {
            let torrent = format!(
                r#"{{"id":55,"name":"Arrival.2016","hash":"{H_IMAX}","size":264475,"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":1,"name":"Arrival.2016/Arrival.2016.mkv","short_name":"Arrival.2016.mkv","size":264475}}]}}"#
            );
            if method == "POST" && path.starts_with("/v1/api/torrents/createtorrent") {
                return Some(r#"{"success":true,"data":{"torrent_id":55,"hash":""}}"#.into());
            }
            if method == "POST" && path.starts_with("/v1/api/torrents/controltorrent") {
                return Some(r#"{"success":true}"#.into());
            }
            if path.starts_with("/v1/api/torrents/mylist?id=55") {
                return Some(format!(r#"{{"success":true,"data":{torrent}}}"#));
            }
            if path.starts_with("/v1/api/torrents/requestdl") {
                return Some(format!(r#"{{"success":true,"data":"{cdn}"}}"#));
            }
            torbox(method, path, "")
        }),
    );
    let a = s.http.addr();
    let found = find(a, r#"{"kind":"movie","tmdb":329865}"#);
    // Three instantly available releases, read after ranking; the uncached one never is.
    assert_eq!(found.n("probed"), 3.0);
    let releases = found.get("releases").unwrap().arr();
    for r in releases {
        let probed = r.get("facts").unwrap().get("probed").and_then(Value::bool);
        assert_eq!(
            probed == Some(true),
            r.s("hash") != H_REMUX,
            "{}",
            r.to_json()
        );
    }
    // What the file says wins over its name.
    let read = releases.iter().find(|r| r.s("hash") == H_1080).unwrap();
    assert_eq!(read.get("facts").unwrap().s("res"), "64p");
    reason(&found);
    // Each temporary torrent was removed again.
    let torbox_log = s._fakes[0].seen();
    let removed = torbox_log
        .iter()
        .filter(|l| l.starts_with("POST /v1/api/torrents/controltorrent"))
        .count();
    assert_eq!(removed, 3, "{torbox_log:?}");
    assert!(torbox_log
        .iter()
        .filter(|l| l.contains("createtorrent"))
        .all(|l| l.contains("add_only_if_cached")));

    // Asked again, the same files aren't read twice.
    let again = find(a, r#"{"kind":"movie","tmdb":329865}"#);
    assert_eq!(again.n("probed"), 0.0);
}

#[test]
fn smart_search_verifies_corrected_titles() {
    let s = setup();
    let a = s.http.addr();
    let r = get(a, "/api/tmdb/search?kind=smart&q=arivl", Some(ADMIN)).json();
    let hit = &r.get("results").unwrap().arr()[0];
    assert_eq!(hit.n("tmdb"), 329865.0);
    assert_eq!(hit.s("kind"), "movie");
    let cached = get(a, "/api/tmdb/search?kind=smart&q=ARIVL", Some(ADMIN)).json();
    assert_eq!(cached.to_json(), r.to_json());
    assert_eq!(s.ai.seen().len(), 1);
    assert!(s.ai.seen()[0].contains("disabled"));
    let r = get(
        a,
        "/api/tmdb/search?kind=smart&q=magnet%3Aarivl",
        Some(ADMIN),
    )
    .json();
    assert!(r.get("results").unwrap().arr().is_empty());

    let m = get(a, "/api/tmdb/search?kind=multi&q=Arrival", Some(ADMIN)).json();
    let mh = m.get("results").unwrap().arr();
    assert_eq!(mh.len(), 2);
    assert_eq!(mh[0].s("kind"), "movie");
    assert_eq!(mh[0].n("tmdb"), 329865.0);
    assert_eq!(mh[1].s("kind"), "show");
    assert_eq!(mh[1].n("tmdb"), 70523.0);
}

#[test]
fn smart_search_preserves_order_and_respects_opt_out() {
    let s = setup();
    let a = s.http.addr();
    let r = get(a, "/api/tmdb/search?kind=smart&q=two%20titles", Some(ADMIN)).json();
    let hits = r.get("results").unwrap().arr();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].s("title"), "Dark");
    assert_eq!(hits[1].s("title"), "Arrival");
    post_json(a, "/api/releases/prefs", Some(ADMIN), r#"{"ai":false}"#);
    let r = get(a, "/api/tmdb/search?kind=smart&q=arivl", Some(ADMIN)).json();
    assert!(r.get("results").unwrap().arr().is_empty());
    assert_eq!(s.ai.seen().len(), 1);
}
