//! The web manager's release tools: probing releases, reading a written instruction, smart
//! search, title details from TMDB, and removing one server copy safely. TMDB, the release
//! index, TorBox and DeepSeek are stand-ins on loopback.

use crate::util;

use server::Config;
use shared::json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use util::*;

const PLAYER: &str = "mc_made-up-player-key-0011";
const ADMIN: &str = "mc_made-up-admin-key-0012";

type Answer = dyn Fn(&str, &str, &str) -> Option<String> + Send + Sync;

/// A stand-in server: `answer(method, path, body)` gives a 200 body or `None` (404).
/// Every request is recorded as `METHOD path body`.
struct Fake {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Fake {
    fn start(answer: Arc<Answer>) -> Fake {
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
const H_IMAX: &str = "2222222222222222222222222222222222222222";
const H_1080: &str = "3333333333333333333333333333333333333333";
const H_FRENCH: &str = "4444444444444444444444444444444444444444";

fn tmdb(_: &str, path: &str, _: &str) -> Option<String> {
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

fn torrentio(_: &str, path: &str, _: &str) -> Option<String> {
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
fn deepseek(_: &str, path: &str, input: &str) -> Option<String> {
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
    Some(ai_says(content))
}

/// What DeepSeek sends when `content` is what its AI wrote.
fn ai_says(content: &str) -> String {
    let mut msg = Value::obj();
    msg.push("content", content);
    let mut choice = Value::obj();
    choice.push("message", msg);
    let mut root = Value::obj();
    root.push("choices", Value::Arr(vec![choice]));
    root.to_json()
}

struct Setup {
    lib: Library,
    _core: server::Handle,
    http: server::doors::http::HttpHandle,
    ai: Fake,
    _fakes: Vec<Fake>,
}

fn setup_with(torbox_answer: Arc<Answer>) -> Setup {
    setup_with_ai(torbox_answer, Arc::new(deepseek))
}

fn setup_with_ai(torbox_answer: Arc<Answer>, ai_answer: Arc<Answer>) -> Setup {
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
        _core: core,
        http,
        ai,
        _fakes: vec![tb, tm, ti],
    }
}

fn setup() -> Setup {
    setup_with(Arc::new(torbox))
}

fn find(a: SocketAddr, body: &str) -> Value {
    let r = post_json(a, "/api/releases/find", Some(ADMIN), body);
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

fn reason(found: &Value) -> String {
    let r = found.s("reason").to_string();
    assert!(!r.is_empty());
    assert!(r.chars().count() <= 120, "{r}");
    r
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
    let s = setup_with(Arc::new(move |method: &str, path: &str, _: &str| {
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
    }));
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
fn nothing_is_looked_into_while_torbox_doesnt_say_what_is_there_already() {
    let s = setup_with(Arc::new(|method: &str, path: &str, _: &str| {
        // TorBox gives the id of a torrent that is there already, too.
        if method == "POST" && path.starts_with("/v1/api/torrents/createtorrent") {
            return Some(r#"{"success":true,"data":{"torrent_id":55,"hash":""}}"#.into());
        }
        if path.starts_with("/v1/api/torrents/mylist") {
            return None;
        }
        torbox(method, path, "")
    }));
    let found = find(s.http.addr(), r#"{"kind":"movie","tmdb":329865}"#);
    assert_eq!(found.n("probed"), 0.0);
    assert_eq!(found.get("releases").unwrap().arr().len(), 4);
    let log = s._fakes[0].seen();
    assert!(!log.iter().any(|l| l.starts_with("POST")), "{log:?}");
}

#[test]
fn a_release_is_as_big_as_the_index_says() {
    let s = setup();
    let found = find(
        s.http.addr(),
        r#"{"kind":"movie","tmdb":329865,"probe":false,"prefs":{"size":{"value":"max","param":"21","required":true}}}"#,
    );
    let releases = found.get("releases").unwrap().arr();
    let r = releases.iter().find(|r| r.s("hash") == H_IMAX).unwrap();
    let checks = r.get("checks").unwrap().arr();
    let size = checks.iter().find(|c| c.s("label") == "Under 21 GB");
    assert_eq!(size.unwrap().s("state"), "confirmed", "{}", r.to_json());
}

/// Searches with an AI that answers `said`, where `@` and the start of a release's hash stand
/// for the number it was shown under.
fn find_when_the_ai_says(searches: &[(&str, &str)], check: impl Fn(usize, &Value)) {
    let said = Arc::new(Mutex::new(String::new()));
    let now = said.clone();
    let ai = move |_: &str, _: &str, input: &str| {
        let asked = shared::json::parse(input).ok()?;
        let question = asked.get("messages")?.arr().last()?.s("content");
        let question = shared::json::parse(question).ok()?;
        let mut answer = now.lock().unwrap().clone();
        for c in question.get("candidates")?.arr() {
            let name = match c.n("size_gb") as i64 {
                78 => "@remux",
                21 => "@imax",
                7 => "@1080",
                _ => "@french",
            };
            answer = answer.replace(name, &c.n("i").to_string());
        }
        Some(ai_says(&answer))
    };
    let s = setup_with_ai(Arc::new(torbox), Arc::new(ai));
    for (i, (wanted, answer)) in searches.iter().enumerate() {
        *said.lock().unwrap() = answer.to_string();
        let asked = format!(r#"{{"kind":"movie","tmdb":329865,"probe":false,{wanted}}}"#);
        let found = find(s.http.addr(), &asked);
        assert_eq!(found.get("ai_analyzed").and_then(Value::bool), Some(true));
        // Whatever is recommended, all of them can still be looked through.
        assert_eq!(found.get("releases").unwrap().arr().len(), 4);
        check(i, &found);
    }
}

/// The hash of what is recommended, or "".
fn recommended(found: &Value) -> &str {
    let place = found.get("recommended").and_then(Value::num);
    place.map_or("", |i| {
        found.get("releases").unwrap().arr()[i as usize].s("hash")
    })
}

fn at_most(gb: u32, required: bool) -> String {
    format!(r#""prefs":{{"size":{{"value":"max","param":"{gb}","required":{required}}}}}"#)
}

#[test]
fn the_ai_cannot_recommend_what_fails_a_requirement() {
    let (four, ten) = (at_most(4, true), at_most(10, true));
    let atmos = r#""prefs":{"audio":{"value":"atmos","required":true}}"#;
    let remux = r#"{"recommended":@remux,"reason":"The AI's.","items":[{"i":@remux,"pick":"Best overall"},{"i":@1080}]}"#;
    let unknown = r#"{"recommended":99,"reason":"The AI's.","items":[{"i":@remux}]}"#;
    let own_exclusion = r#"{"recommended":@french,"reason":"The AI's.","items":[{"i":@french,"exclude":true},{"i":@imax}]}"#;
    let unsure = r#"{"recommended":@1080,"reason":"The AI's.","items":[{"i":@1080}]}"#;
    let all_out =
        r#"{"recommended":@1080,"reason":"The AI's.","items":[{"i":@1080,"exclude":true}]}"#;
    let searches = [
        (&*four, remux, "", "No release meets Under 4 GB."),
        (&*four, unknown, "", "No release meets Under 4 GB."),
        (&*ten, remux, H_1080, "1080p WEB-DL, instant."),
        (&*ten, unknown, H_1080, "1080p WEB-DL, instant."),
        (r#""note":"x""#, own_exclusion, H_IMAX, "4K Dolby Vision"),
        // Nobody knows whether it has Atmos: that isn't enough for a requirement.
        (atmos, unsure, H_IMAX, "4K Dolby Vision"),
        // The only one that meets the requirement is one the AI rules out.
        (&*ten, all_out, "", "Nothing here fits"),
    ];
    let asked: Vec<_> = searches.iter().map(|s| (s.0, s.1)).collect();
    find_when_the_ai_says(&asked, |i, found| {
        assert_eq!(recommended(found), searches[i].2, "{i}: {}", reason(found));
        assert!(
            reason(found).starts_with(searches[i].3),
            "{i}: {}",
            reason(found)
        );
    });
}

#[test]
fn what_the_ai_may_recommend_stays_its_choice() {
    let (four_at_best, thirty) = (at_most(4, false), at_most(30, true));
    let remux = r#"{"recommended":@remux,"reason":"The AI's.","items":[{"i":@remux}]}"#;
    // Not what the server would take, and not among the items either.
    let smaller = r#"{"recommended":@1080,"reason":"The AI's.","items":[{"i":@imax}]}"#;
    let none = r#"{"recommended":null,"reason":"The AI's.","items":[{"i":@imax}]}"#;
    let searches = [
        (&*four_at_best, remux, H_REMUX),
        (&*thirty, smaller, H_1080),
        (&*thirty, none, ""),
    ];
    let asked: Vec<_> = searches.iter().map(|s| (s.0, s.1)).collect();
    find_when_the_ai_says(&asked, |i, found| {
        assert_eq!(recommended(found), searches[i].2, "{i}");
        assert_eq!(reason(found), "The AI's.", "{i}");
    });
}

#[test]
fn the_current_copy_is_not_kept_when_it_fails_a_requirement() {
    let keep = r#"{"recommended":null,"keep_current":true,"reason":"Keep it.","items":[{"i":@remux},{"i":@1080}]}"#;
    let have = |hash: &str| format!(r#""current":{{"hash":"{hash}"}},{}"#, at_most(10, true));
    let (too_big, fits, unlisted) = (have(H_REMUX), have(H_1080), have(""));
    let none = at_most(10, true);
    let searches = [
        (&*too_big, false, H_1080),
        (&*fits, true, ""),
        // A copy that isn't among the releases can't be judged here.
        (&*unlisted, true, ""),
        // There is no copy to keep.
        (&*none, false, H_1080),
    ];
    let asked: Vec<_> = searches.iter().map(|s| (s.0, keep)).collect();
    find_when_the_ai_says(&asked, |i, found| {
        let kept = found.get("keep_current").and_then(Value::bool);
        assert_eq!(kept, Some(searches[i].1), "{i}");
        assert_eq!(recommended(found), searches[i].2, "{i}");
        assert_eq!(reason(found) == "Keep it.", searches[i].1, "{i}");
    });
}

#[test]
fn torbox_file_names_go_to_the_ai_only_when_the_owner_lets_it_read() {
    // The one film in the account, by id; 0: none.
    let there = Arc::new(AtomicUsize::new(0));
    let show = there.clone();
    let s = setup_with(Arc::new(move |method: &str, path: &str, _: &str| {
        let id = show.load(Ordering::Relaxed);
        if id == 0 || !path.starts_with("/v1/api/torrents/mylist") {
            return torbox(method, path, "");
        }
        let name = "\u{41f}\u{440}\u{438}\u{43c}\u{435}\u{440}.2016.mkv";
        Some(format!(
            r#"{{"success":true,"data":[{{"id":{id},"name":"{name}","hash":"{H_FRENCH}","size":0,"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":1,"name":"{name}","short_name":"{name}","size":0}}]}}]}}"#
        ))
    }));
    let a = s.http.addr();
    let asked = || s.ai.seen().iter().any(|l| l.contains("Filename"));
    // Asking for a film nobody knows has the account's films looked at again.
    let look = || {
        get(a, "/api/torbox", Some(ADMIN));
        get(a, "/api/v1/stream/nobody", Some(ADMIN));
    };
    post_json(a, "/api/releases/prefs", Some(ADMIN), r#"{"ai":false}"#);
    there.store(7, Ordering::Relaxed);
    let looked_up = || s._fakes[1].seen().iter().any(|l| l.contains("%D0%9F"));
    let until = |done: &dyn Fn() -> bool| {
        for _ in 0..100 {
            look();
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };
    // Its title is looked up as it is.
    assert!(until(&looked_up), "{:?}", s._fakes[1].seen());
    assert!(!asked(), "{:?}", s.ai.seen());
    post_json(a, "/api/releases/prefs", Some(ADMIN), r#"{"ai":true}"#);
    there.store(8, Ordering::Relaxed);
    assert!(until(&asked), "{:?}", s.ai.seen());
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
