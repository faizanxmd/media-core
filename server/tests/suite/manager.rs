//! The web manager's release tools: probing releases, reading a written instruction, smart
//! search, title details from TMDB, and deleting titles. TMDB, the release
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
        "/3/tv/70523/season/1" => {
            r#"{"id":1,"name":"Season 1","poster_path":"/season.jpg","episodes":[{"episode_number":1,"name":"Secrets","overview":"A boy is gone.","still_path":"/one.jpg","air_date":"2017-12-01","runtime":51},{"episode_number":2,"name":"Lies","still_path":"/two.jpg"}]}"#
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

/// DeepSeek answering with a sensible reading plus things that can't be used: an unknown
/// key, an unknown word and a long "unsupported" phrase.
fn deepseek(_: &str, path: &str, input: &str) -> Option<String> {
    if path != "/chat" {
        return None;
    }
    let content = r#"{"prefer":["imax"],"must":["lang:english","super-hdr"],"mastering":"best","unsupported":["make it look like the cinema I went to in 2016, the one with the very large screen downtown"]}"#;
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
    // Unknown keys from the model are dropped and unknown words told; long text is capped.
    assert!(prefs.get("mastering").is_none());
    assert!(prefs.get("hdr").is_none());
    let told = got.get("unsupported").unwrap().arr();
    assert_eq!(told[0].str(), Some("super-hdr"));
    for u in told {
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

fn listed(a: SocketAddr, name: &str) -> bool {
    let lib = get(a, "/api/v2/library", Some(ADMIN)).json();
    let titles = lib.get("titles").unwrap().arr();
    titles.iter().any(|t| t.s("title") == name)
}

fn delete(a: SocketAddr, what: &str) -> Resp {
    post_json(a, "/api/library/delete", Some(ADMIN), what)
}

/// The TorBox account as it is told: what is in it, and whether it does as it is asked.
#[derive(Default)]
struct Account {
    torrents: Mutex<Vec<(u64, String)>>,
    refuses: AtomicBool,
}

impl Account {
    fn holding(torrents: Vec<(u64, String)>) -> (Arc<Account>, Setup) {
        let account = Arc::new(Account {
            torrents: Mutex::new(torrents),
            ..Account::default()
        });
        let it = account.clone();
        let answer = move |method: &str, path: &str, body: &str| it.answer(method, path, body);
        (account, setup_with(Arc::new(answer)))
    }

    fn answer(&self, method: &str, path: &str, body: &str) -> Option<String> {
        let ok = |data: &str| Some(format!(r#"{{"success":true,"data":{data}}}"#));
        let mut all = self.torrents.lock().unwrap();
        if path.contains("/controltorrent") {
            if self.refuses.load(Ordering::Relaxed) {
                return Some(r#"{"success":false,"detail":"busy"}"#.into());
            }
            all.retain(|(id, _)| !body.contains(&format!(":{id}")));
            return ok("null");
        }
        if path.contains("/createtorrent") {
            all.push((23, ready(23, H_IMAX)));
            return ok(r#"{"torrent_id":23,"hash":""}"#);
        }
        if let Some((_, id)) = path.split_once("/mylist?id=") {
            let it = all.iter().find(|(n, _)| id.starts_with(&n.to_string()))?;
            return ok(&it.1);
        }
        if path.contains("/mylist") {
            let all: Vec<_> = all.iter().map(|(_, t)| t.as_str()).collect();
            return ok(&format!("[{}]", all.join(",")));
        }
        torbox(method, path, body)
    }

    fn wait_until_empty(&self) {
        for _ in 0..200 {
            if self.torrents.lock().unwrap().is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("TorBox still has it");
    }
}

#[test]
fn a_deleted_title_goes_from_the_disk_torbox_and_the_list_at_once() {
    let (account, s) = Account::holding(vec![(22, ready(22, H_IMAX))]);
    let a = s.http.addr();
    s._core.app().sync_torbox_library().unwrap();
    let title = title_named(a, "Arrival");
    let page = || {
        let path = format!("/api/v2/title/{}", title.s("id"));
        get(a, &path, Some(ADMIN))
            .json()
            .get("title")
            .unwrap()
            .clone()
    };
    let editions = page().get("editions").unwrap().arr().to_vec();
    let files: Vec<_> = editions
        .iter()
        .flat_map(|e| e.get("files").unwrap().arr().to_vec())
        .collect();
    assert_eq!(files.len(), 2, "{}", page().to_json());
    let folder = s.lib.root.join("Movies/Arrival (2016)");
    assert!(folder.exists());

    // One copy of the two: the other stays, and so does the title.
    let here = files.iter().find(|f| f.s("best") == "local_permanent");
    let what = format!(r#"{{"file_id":"{}"}}"#, here.unwrap().s("id"));
    let r = delete(a, &what);
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(!folder.exists(), "its subtitles and folder go along");
    assert_eq!(delete(a, &what).status, 404);
    let title = title_named(a, "Arrival");
    assert_eq!(title.get("storage").unwrap().n("files"), 1.0);
    assert_eq!(account.torrents.lock().unwrap().len(), 1);

    let r = delete(a, &format!(r#"{{"id":"{}"}}"#, title.s("id")));
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(!listed(a, "Arrival") && listed(a, "Sicario"));
    account.wait_until_empty();
    assert!(s
        .lib
        .root
        .join("Movies/Sicario (2015)/Sicario (2015).mkv")
        .exists());
}

#[test]
fn a_deleted_title_stays_away_until_torbox_deletes_it_or_it_is_added_again() {
    let (account, s) = Account::holding(vec![(22, ready(22, H_IMAX))]);
    let (a, app) = (s.http.addr(), s._core.app());
    app.sync_torbox_library().unwrap();
    account.refuses.store(true, Ordering::Relaxed);
    let id = title_named(a, "Arrival").s("id").to_string();
    let r = delete(a, &format!(r#"{{"id":"{id}"}}"#));
    assert_eq!(r.status, 200, "{}", r.text());
    app.sync_torbox_library().unwrap();
    assert!(!listed(a, "Arrival"));
    assert_eq!(account.torrents.lock().unwrap().len(), 1);
    // A server that starts again still knows.
    let saved = s.lib.dir.join("state/v2/torbox-leaving.json");
    assert!(std::fs::read_to_string(&saved).unwrap().contains(H_IMAX));

    account.refuses.store(false, Ordering::Relaxed);
    app.clear_torbox();
    account.wait_until_empty();

    // The same release added again is there to stay.
    let asked = format!(
        r#"{{"hash":"{H_IMAX}","mode":"stream","title":"Arrival","year":2016,"tmdb":329865}}"#
    );
    let r = post_json(a, "/api/torbox/grab", Some(ADMIN), &asked);
    assert_eq!(r.status, 200, "{}", r.text());
    app.clear_torbox();
    app.sync_torbox_library().unwrap();
    assert!(listed(a, "Arrival"));
    assert!(!std::fs::read_to_string(&saved).unwrap().contains(H_IMAX));
}

#[test]
fn what_came_as_one_download_is_only_deleted_together_after_a_yes() {
    let file = |season: u64| {
        format!(
            r#"{{"id":{season},"name":"Dark/Dark.S0{season}E01.mkv","short_name":"Dark.S0{season}E01.mkv","size":314572800}}"#
        )
    };
    let both = format!(
        r#"{{"id":66,"name":"Dark.S01-S02.1080p.WEB-DL","hash":"{H_REMUX}","size":629145600,"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{},{}]}}"#,
        file(1),
        file(2)
    );
    let (account, s) = Account::holding(vec![(66, both)]);
    let a = s.http.addr();
    s._core.app().sync_torbox_library().unwrap();
    let show = title_named(a, "Dark").s("id").to_string();
    let page = get(a, &format!("/api/v2/title/{show}"), Some(ADMIN)).json();
    let seasons = page.get("title").unwrap().get("children").unwrap().arr();
    let first = seasons.iter().find(|s| s.n("season") == 1.0).unwrap();
    let id = first.s("id");

    let check = |id: &str| {
        let r = get(a, &format!("/api/library/delete?id={id}"), Some(ADMIN)).json();
        r.get("also").unwrap().to_json()
    };
    assert_eq!(check(&show), "[]");
    assert_eq!(check(id), r#"["Dark season 2"]"#);
    let r = delete(a, &format!(r#"{{"id":"{id}"}}"#));
    assert_eq!(r.status, 409);
    assert!(r.text().contains("Dark season 2"), "{}", r.text());
    assert!(listed(a, "Dark"));

    let r = delete(a, &format!(r#"{{"id":"{id}","also":true}}"#));
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(!listed(a, "Dark"));
    account.wait_until_empty();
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
        Files::serve(TcpListener::bind("127.0.0.1:0").unwrap(), body)
    }

    fn serve(ln: TcpListener, body: Vec<u8>) -> Files {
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
    let facts = read.get("facts").unwrap();
    assert_eq!(facts.s("res"), "64p");
    assert!((facts.n("dar") - facts.n("w") / facts.n("h")).abs() < 0.001);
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

    // Asking for IMAX after a normal search can still measure the visible picture.
    let framing = r#"{"kind":"movie","tmdb":329865,"note":"Prefer IMAX"}"#;
    let first = find(
        a,
        r#"{"kind":"movie","tmdb":329865,"note":"Prefer IMAX","background":true}"#,
    );
    let pending = first.get("pending").unwrap();
    assert!(!pending.arr().is_empty());
    let body = format!(r#"{{"files":{}}}"#, pending.to_json());
    let path = "/api/releases/progress";
    assert_eq!(post_json(a, path, Some(PLAYER), &body).status, 403);
    let start = std::time::Instant::now();
    loop {
        let response = post_json(a, path, Some(ADMIN), &body);
        assert_eq!(response.status, 200);
        let update = response.json();
        assert!(update
            .get("measurements")
            .unwrap()
            .arr()
            .iter()
            .any(|m| m.n("dar") > 0.0));
        if update.get("reading").unwrap().bool() == Some(false) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(find(a, framing).n("probed"), 0.0);
}

/// A film TorBox has ready, as it lists one: big enough for the library.
fn ready(id: u64, hash: &str) -> String {
    format!(
        r#"{{"id":{id},"name":"Arrival.2016","hash":"{hash}","size":314572800,"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":1,"name":"Arrival.2016/Arrival.2016.mkv","short_name":"Arrival.2016.mkv","size":314572800}}]}}"#
    )
}

const LISTED: [(u64, &str); 3] = [(22, H_IMAX), (33, H_1080), (44, H_FRENCH)];

/// The torrents that were deleted from the account.
fn deleted(s: &Setup) -> Vec<u64> {
    let log = s._fakes[0].seen();
    let orders = log.iter().filter(|l| l.contains("controltorrent"));
    let ids = LISTED.map(|(id, _)| id);
    let mut gone: Vec<u64> = orders
        .filter_map(|l| ids.into_iter().find(|id| l.contains(&format!(":{id}"))))
        .collect();
    gone.sort();
    gone
}

/// Adds the IMAX release by `add` while a search is reading it, then lets the search end.
fn add_during_a_look(add: impl Fn(SocketAddr)) -> Setup {
    // Says nothing until the release is added, so that the look at it goes on.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let link = format!("http://{}/film.mkv", silent.local_addr().unwrap());
    let added = AtomicBool::new(false);
    let s = setup_with(Arc::new(move |method: &str, path: &str, body: &str| {
        let ok = |data: &str| Some(format!(r#"{{"success":true,"data":{data}}}"#));
        if path.contains("/createtorrent") {
            let (id, _) = LISTED.into_iter().find(|(_, h)| body.contains(h))?;
            if !body.contains("add_only_if_cached") {
                added.store(true, Ordering::Relaxed);
            }
            return ok(&format!(r#"{{"torrent_id":{id},"hash":""}}"#));
        }
        if path.contains("/controltorrent") {
            return ok("null");
        }
        if path.contains("/requestdl") {
            return path
                .contains("torrent_id=22")
                .then(|| ok(&format!(r#""{link}""#)))?;
        }
        if let Some((_, id)) = path.split_once("/mylist?id=") {
            let (id, hash) = LISTED
                .into_iter()
                .find(|(n, _)| id.starts_with(&n.to_string()))?;
            return ok(&ready(id, hash));
        }
        if path.contains("/mylist") && added.load(Ordering::Relaxed) {
            return ok(&format!("[{}]", ready(22, H_IMAX)));
        }
        torbox(method, path, body)
    }));
    let a = s.http.addr();
    std::thread::scope(|threads| {
        let search = threads.spawn(|| find(a, r#"{"kind":"movie","tmdb":329865}"#));
        let reading = silent.accept().unwrap();
        add(a);
        drop(reading);
        let clip = std::fs::read(data("clip.mkv")).unwrap();
        let _clip = Files::serve(silent, clip);
        search.join().unwrap();
    });
    s
}

#[test]
fn a_release_added_while_it_is_looked_into_stays() {
    let s = add_during_a_look(|a| {
        let asked = format!(r#"{{"hash":"{H_IMAX}","title":"Arrival","year":2016,"tmdb":329865}}"#);
        let r = post_json(a, "/api/torbox/grab", Some(ADMIN), &asked);
        assert_eq!(r.status, 200, "{}", r.text());
        // It is in the library at once, not only when the search is over.
        assert!(!r.json().s("title_id").is_empty(), "{}", r.text());
    });
    assert_eq!(deleted(&s), [33, 44]);
}

#[test]
fn a_magnet_link_added_while_it_is_looked_into_stays() {
    let s = add_during_a_look(|a| {
        let asked = format!(r#"{{"magnet":"magnet:?xt=urn:btih:{H_IMAX}&dn=Arrival"}}"#);
        let r = post_json(a, "/api/torbox/add", Some(ADMIN), &asked);
        assert_eq!(r.status, 200, "{}", r.text());
    });
    assert_eq!(deleted(&s), [33, 44]);
}

#[test]
fn a_look_never_removes_a_torrent_that_was_there_under_another_hash() {
    let s = setup_with(Arc::new(|method: &str, path: &str, body: &str| {
        if path.contains("/createtorrent") {
            let (id, _) = LISTED.into_iter().find(|(_, h)| body.contains(h))?;
            return Some(format!(
                r#"{{"success":true,"data":{{"torrent_id":{id},"hash":""}}}}"#
            ));
        }
        if path.contains("/mylist?bypass") {
            let mine = ready(22, H_REMUX);
            return Some(format!(r#"{{"success":true,"data":[{mine}]}}"#));
        }
        if path.contains("/controltorrent") {
            return Some(r#"{"success":true}"#.into());
        }
        torbox(method, path, body)
    }));
    find(s.http.addr(), r#"{"kind":"movie","tmdb":329865}"#);
    assert_eq!(deleted(&s), [33, 44]);
}

/// A season of Dark at TorBox, there once it is added (`there`).
fn a_season(there: Arc<AtomicBool>) -> Setup {
    let file = |n: u64| {
        format!(
            r#"{{"id":{n},"name":"Dark.S01/Dark.S01E0{n}.mkv","short_name":"Dark.S01E0{n}.mkv","size":314572800}}"#
        )
    };
    let season = format!(
        r#"{{"id":66,"name":"Dark.S01.1080p.WEB-DL","hash":"{H_REMUX}","size":629145600,"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{},{}]}}"#,
        file(1),
        file(2)
    );
    setup_with(Arc::new(move |method: &str, path: &str, body: &str| {
        let ok = |data: &str| Some(format!(r#"{{"success":true,"data":{data}}}"#));
        if path.contains("/createtorrent") {
            there.store(true, Ordering::Relaxed);
            return ok(r#"{"torrent_id":66,"hash":""}"#);
        }
        if path.contains("/mylist?id=66") {
            return ok(&season);
        }
        if path.contains("/mylist") && there.load(Ordering::Relaxed) {
            return ok(&format!("[{season}]"));
        }
        torbox(method, path, body)
    }))
}

/// The page of the show Dark: its two episodes, all from TorBox, under the show's own TMDB id.
fn assert_dark_is_there(a: SocketAddr) {
    let show = title_named(a, "Dark");
    assert_eq!(show.s("kind"), "show");
    assert_eq!(show.n("tmdb_id"), 70523.0, "{}", show.to_json());
    assert_eq!(show.n("episodes"), 2.0, "{}", show.to_json());
}

#[test]
fn a_season_is_added_to_stream_without_saving_it() {
    let s = a_season(Arc::default());
    let a = s.http.addr();
    let asked = format!(
        r#"{{"hash":"{H_REMUX}","mode":"stream","kind":"show","title":"Dark","year":2017,"tmdb":70523}}"#
    );
    let r = post_json(a, "/api/torbox/grab", Some(ADMIN), &asked);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json().get("ready").and_then(Value::bool), Some(true));
    assert!(r.json().get("job").is_none(), "{}", r.text());
    assert_dark_is_there(a);
    let jobs = get(a, "/api/jobs", Some(ADMIN)).json();
    assert!(jobs.get("jobs").unwrap().arr().is_empty());
    // TMDB numbers films and shows apart: the film with the show's number is another title.
    let asked = s._fakes[1].seen();
    assert!(
        !asked.iter().any(|l| l.contains("/movie/70523")),
        "{asked:?}"
    );
}

#[test]
fn episodes_at_torbox_get_their_names_and_pictures_from_tmdb() {
    let s = a_season(Arc::default());
    let a = s.http.addr();
    let asked = format!(
        r#"{{"hash":"{H_REMUX}","mode":"stream","kind":"show","title":"Dark","year":2017,"tmdb":70523}}"#
    );
    let r = post_json(a, "/api/torbox/grab", Some(ADMIN), &asked);
    assert_eq!(r.status, 200, "{}", r.text());
    let page = |id: &str| {
        let r = get(a, &format!("/api/v2/title/{id}"), Some(ADMIN)).json();
        r.get("title").unwrap().clone()
    };
    let show = page(title_named(a, "Dark").s("id"));
    let season = show.get("children").unwrap().arr()[0].s("id").to_string();
    for _ in 0..2 {
        let r = post_json(a, "/api/tmdb/sync", Some(ADMIN), "{}");
        assert_eq!(r.status, 200, "{}", r.text());
        let season = page(&season);
        assert_eq!(season.s("title"), "Season 1");
        assert_eq!(season.get("meta").unwrap().s("poster"), "/season.jpg");
        let episodes = season.get("children").unwrap().arr();
        let told = |e: &Value| {
            (
                e.s("title").to_string(),
                e.get("meta").unwrap().s("still").to_string(),
            )
        };
        let told: Vec<_> = episodes.iter().map(told).collect();
        let one = ("Secrets".to_string(), "/one.jpg".to_string());
        assert_eq!(told, [one, ("Lies".into(), "/two.jpg".into())]);
    }
    // What is known isn't asked for again.
    let asked = s._fakes[1].seen();
    let season = asked.iter().filter(|l| l.contains("/70523/season/1"));
    assert_eq!(season.count(), 1, "{asked:?}");
}

#[test]
fn an_episode_nobody_introduced_is_looked_up_as_a_show() {
    let s = a_season(Arc::new(AtomicBool::new(true)));
    let a = s.http.addr();
    let known = |t: &Value| t.s("title") == "Dark" && t.n("tmdb_id") == 70523.0;
    for _ in 0..100 {
        get(a, "/api/torbox", Some(ADMIN));
        get(a, "/api/v1/stream/nobody", Some(ADMIN));
        let all = get(a, "/api/v2/library", Some(ADMIN)).json();
        if all.get("titles").unwrap().arr().iter().any(known) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_dark_is_there(a);
    let asked = s._fakes[1].seen();
    assert!(
        !asked.iter().any(|l| l.contains("/search/movie")),
        "{asked:?}"
    );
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

/// A server whose AI says what it is told to.
struct Finder {
    s: Setup,
    said: Arc<Mutex<String>>,
}

impl Finder {
    fn new() -> Finder {
        let said = Arc::new(Mutex::new(String::new()));
        let now = said.clone();
        let ai = move |_: &str, _: &str, _: &str| {
            let said = now.lock().unwrap();
            (!said.is_empty()).then(|| ai_says(&said))
        };
        let s = setup_with_ai(Arc::new(torbox), Arc::new(ai));
        Finder { s, said }
    }

    /// Searches while the AI answers `said`, or is down when that is empty. `asked` is what
    /// the page sends besides the title.
    fn find(&self, asked: &str, said: &str) -> Value {
        *self.said.lock().unwrap() = said.into();
        let asked = format!(r#"{{"kind":"movie","tmdb":329865,"probe":false,{asked}}}"#);
        let found = find(self.s.http.addr(), &asked);
        // Whatever is recommended, all of them can still be looked through.
        assert_eq!(found.get("releases").unwrap().arr().len(), 4);
        found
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

/// The film takes 116 minutes: its releases have about 96, 26, 9 and 23 Mb/s.
#[test]
fn typed_limits_are_kept_by_the_server() {
    let f = Finder::new();
    for (note, said, wanted, starts) in [
        (
            "must be under 10 GB",
            r#"{"max_gb":10}"#,
            H_1080,
            "1080p WEB-DL, instant.",
        ),
        (
            "under 4 GB",
            r#"{"max_gb":4}"#,
            "",
            "No release meets Under 4 GB.",
        ),
        (
            "at least 40 GB",
            r#"{"min_gb":40}"#,
            H_REMUX,
            "4K Dolby Vision remux",
        ),
        (
            "10 to 20 GB",
            r#"{"min_gb":10,"max_gb":20}"#,
            H_FRENCH,
            "4K HDR WEB-DL",
        ),
        (
            "at least 30 Mbps",
            r#"{"min_mbps":30}"#,
            H_REMUX,
            "4K Dolby Vision remux",
        ),
        (
            "at least 200 Mbps",
            r#"{"min_mbps":200}"#,
            "",
            "No release meets At least 200 Mb/s.",
        ),
        (
            "under 15 Mbps",
            r#"{"max_mbps":15}"#,
            H_1080,
            "1080p WEB-DL",
        ),
        (
            "4K, no Dolby Vision",
            r#"{"must":["4k"],"avoid":["dv"]}"#,
            H_FRENCH,
            "4K HDR WEB-DL",
        ),
        ("no 4K", r#"{"avoid":["4k"]}"#, H_1080, "1080p WEB-DL"),
        (
            "the smallest",
            r#"{"order":"smallest"}"#,
            H_1080,
            "1080p WEB-DL, instant. The smallest",
        ),
        // Required, it isn't instant; preferred, what is instant comes first.
        (
            "remux",
            r#"{"must":["remux"]}"#,
            H_REMUX,
            "4K Dolby Vision remux",
        ),
        (
            "prefer remux",
            r#"{"prefer":["remux"]}"#,
            H_IMAX,
            "4K Dolby Vision WEB-DL, instant.",
        ),
        // The AI turned it around.
        (
            "no IMAX, 4K, at least 20 GB",
            r#"{"must":["imax","4k"],"max_gb":20}"#,
            H_REMUX,
            "4K",
        ),
    ] {
        let words = format!(r#""note":"{note}""#);
        // By the server's own words while the AI is down, and then with it.
        for said in ["", said] {
            let found = f.find(&words, said);
            let why = reason(&found);
            assert_eq!(recommended(&found), wanted, "{note}: {why}");
            assert!(why.starts_with(starts), "{note}: {why}");
            let asked = found.get("asked").unwrap();
            assert_eq!(
                asked.s("source"),
                if said.is_empty() { "basic" } else { "ai" }
            );
            assert_eq!(asked.get("notice").is_some(), said.is_empty());
            assert_eq!(found.s("note"), note);
        }
    }
}

#[test]
fn the_ai_reads_the_words_and_never_the_releases() {
    // Whatever it says of releases counts for nothing.
    let said = r#"{"max_gb":10,"recommended":0,"keep_current":true,"reason":"The AI's.","items":[{"i":0}]}"#;
    let both = format!(r#""note":"under 10 GB",{}"#, at_most(30, true));
    let f = Finder::new();
    // Without words there is nothing to read.
    let found = f.find(&at_most(10, true), said);
    assert_eq!(recommended(&found), H_1080);
    assert!(f.s.ai.seen().is_empty() && found.get("asked").is_none());
    let found = f.find(&both, said);
    assert_eq!(recommended(&found), H_1080);
    let sent = f.s.ai.seen();
    assert_eq!(sent.len(), 1);
    for private in ["Arrival", "WEB-DL-GRP", "seeders", "329865", H_1080] {
        assert!(!sent[0].contains(private), "{private} was sent");
    }
}

#[test]
fn saved_preferences_hold_beside_the_typed_words() {
    let f = Finder::new();
    let saved = |gb| format!(r#""note":"4K",{}"#, at_most(gb, true));
    let four = r#"{"must":["4k"]}"#;
    let found = f.find(&saved(20), four);
    assert_eq!(recommended(&found), H_FRENCH);
    let found = f.find(&saved(10), four);
    assert_eq!(recommended(&found), "");
    // One that is only preferred doesn't rule out.
    let words = format!(r#""note":"4K",{}"#, at_most(10, false));
    assert_eq!(recommended(&f.find(&words, four)), H_IMAX);
    // What nobody can confirm isn't recommended either.
    let atmos = r#""prefs":{"audio":{"value":"atmos","required":true}}"#;
    assert_eq!(recommended(&f.find(atmos, "")), H_IMAX);
}

#[test]
fn what_couldnt_be_applied_is_told_with_the_reason() {
    let f = Finder::new();
    let said = r#"{"max_gb":10,"must":["hevc"],"unsupported":["a gaffer's commentary"]}"#;
    let words = r#""note":"under 10 GB, HEVC, a gaffer's commentary""#;
    let found = f.find(words, said);
    assert_eq!(recommended(&found), H_1080);
    let told = found.get("asked").unwrap().get("unsupported").unwrap();
    assert_eq!(told.to_json(), r#"["hevc","a gaffer's commentary"]"#);
    let why = reason(&found);
    assert!(
        why.ends_with("Not applied: hevc; a gaffer's commentary"),
        "{why}"
    );
}

#[test]
fn a_copy_is_kept_only_when_it_fits_and_nothing_is_better() {
    let f = Finder::new();
    let have = |res: &str, hdr: &str, name: &str, gb: u64| {
        let size = gb << 30;
        format!(
            r#""current":{{"hash":"","filename":"{name}.mkv","res":"{res}","hdr":"{hdr}","tracks":["DD+ 5.1 · English"],"size_bytes":{size}}}"#
        )
    };
    let best = have("4K", "Dolby Vision", "Mine.2160p.REMUX", 60);
    let small = have("1080p", "", "Mine.1080p.WEB-DL", 5);
    let ten = at_most(10, true);
    for (asked, kept, wanted) in [
        (best.clone(), true, ""),
        (small.clone(), false, H_IMAX),
        (format!("{best},{ten}"), false, H_1080),
        (format!("{small},{ten}"), true, ""),
        // Only a hash: judged as the release it is.
        (
            format!(r#""current":{{"hash":"{H_REMUX}"}},{ten}"#),
            false,
            H_1080,
        ),
        (
            format!(r#""current":{{"hash":"{H_1080}"}},{ten}"#),
            true,
            "",
        ),
        // Nothing is known of this one.
        (format!(r#""current":{{"hash":""}},{ten}"#), false, H_1080),
        // It fits where nothing else does.
        (format!("{small},{}", at_most(6, true)), true, ""),
    ] {
        let found = f.find(&asked, "");
        let said = found.get("keep_current").and_then(Value::bool);
        assert_eq!(said, Some(kept), "{asked}: {}", reason(&found));
        assert_eq!(recommended(&found), wanted, "{asked}");
    }
}

#[test]
fn the_same_words_are_read_once() {
    let f = Finder::new();
    let (asked, said) = (r#""note":"under 10 GB""#, r#"{"max_gb":10}"#);
    f.find(asked, said);
    f.find(asked, said);
    assert_eq!(f.s.ai.seen().len(), 1);
    // Switched off, not even what it said before counts.
    let a = f.s.http.addr();
    post_json(a, "/api/releases/prefs", Some(ADMIN), r#"{"ai":false}"#);
    let found = f.find(asked, said);
    assert_eq!(found.get("asked").unwrap().s("source"), "basic");
    assert_eq!(recommended(&found), H_1080);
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
    // It couldn't tell. Looking at the account again doesn't mean asking again each time.
    for _ in 0..20 {
        look();
        std::thread::sleep(Duration::from_millis(20));
    }
    let log = s.ai.seen();
    let times = log.iter().filter(|l| l.contains("Filename")).count();
    assert_eq!(times, 1, "{log:?}");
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
