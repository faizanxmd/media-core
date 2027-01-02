//! The v2 library wired into the server: watch progress for TorBox files lands in
//! `<state>/v2/library.db` (and never in `watch.json`), every stream holds the playback gate,
//! the `/api/v2` surface, and `MEDIA_CORE_CACHE=0` still playing. TorBox and its CDN are
//! stand-ins on loopback; nothing leaves the machine.

use crate::common;
use crate::util;

use playback::source::ProtocolDemuxer;
use server::library::folder::path_id;
use server::library::TitleKind;
use server::pictures::{making, strip::strip_path, worker::make_missing};
use server::playing::films::Place;
use server::saving::jobs::State;
use server::{CacheSettings, Config, Handle};
use shared::bytes::HttpOptions;
use shared::container::Demuxer;
use shared::json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use util::*;

const KEY: &str = "mc_made-up-v2-key-0001";
const ADMIN: &str = "mc_made-up-v2-admin-0002";
/// What the CDN says the file is: the test clip, then zeros (TorBox skips videos under
/// 50 MiB as samples).
const CLOUD_SIZE: u64 = 64 << 20;
const HASH_A: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH_B: &str = "89abcdef0123456789abcdef0123456789abcdef";
/// A library film the second TorBox torrent is another copy of.
const LOCAL: &str = "Movies/A Film (2024)/A Film (2024).mkv";

/// The test clip padded with zeros to `CLOUD_SIZE`.
struct Padded(Vec<u8>);

impl common::Body for Padded {
    fn len(&self) -> u64 {
        CLOUD_SIZE
    }
    fn fill(&self, offset: u64, buf: &mut [u8]) {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.0.get(offset as usize + i).copied().unwrap_or(0);
        }
    }
}

impl Padded {
    fn bytes(&self, from: u64, to: u64) -> Vec<u8> {
        let mut out = vec![0u8; (to - from + 1) as usize];
        common::Body::fill(self, from, &mut out);
        out
    }
}

/// TorBox's API as far as these tests go: two ready torrents, each one video, and links to
/// the CDN stand-in.
struct TorBoxMock {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl TorBoxMock {
    fn start(cdn: String) -> TorBoxMock {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        std::thread::spawn(move || {
            ln.set_nonblocking(true).unwrap();
            // Only the first one is ever deleted.
            let mut deleted = false;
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
                let body = answer(&path, &cdn, deleted);
                deleted |= path.contains("controltorrent");
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        TorBoxMock { addr, stop }
    }
}

impl Drop for TorBoxMock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn answer(path: &str, cdn: &str, deleted: bool) -> String {
    let torrent = |id: u64, hash: &str, name: &str| {
        format!(
            r#"{{"id":{id},"name":"{name}","hash":"{hash}","size":{CLOUD_SIZE},"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":3,"name":"{name}/{name}.mkv","short_name":"{name}.mkv","size":{CLOUD_SIZE}}}]}}"#
        )
    };
    let a = torrent(7, HASH_A, "Made.Up.Film.2021.2160p.WEB-DL");
    let b = torrent(8, HASH_B, "A.Film.2024.1080p.WEB-DL");
    if path.starts_with("/v1/api/torrents/controltorrent") {
        return r#"{"success":true}"#.into();
    }
    if deleted && (path.contains("torrent_id=7&") || path.contains("mylist?id=7")) {
        return r#"{"success":false,"detail":"not here"}"#.into();
    }
    if path.starts_with("/v1/api/torrents/requestdl") {
        return format!(r#"{{"success":true,"data":"{cdn}"}}"#);
    }
    if path.starts_with("/v1/api/torrents/mylist?id=7") {
        return format!(r#"{{"success":true,"data":{a}}}"#);
    }
    if path.starts_with("/v1/api/torrents/mylist?id=8") {
        return format!(r#"{{"success":true,"data":{b}}}"#);
    }
    if path.starts_with("/v1/api/torrents/mylist") {
        let all = if deleted { b } else { format!("{a},{b}") };
        return format!(r#"{{"success":true,"data":[{all}]}}"#);
    }
    r#"{"success":false,"detail":"not here"}"#.to_string()
}

struct Setup {
    lib: Library,
    core: Handle,
    http: server::doors::http::HttpHandle,
    state: PathBuf,
    padded: Arc<Padded>,
    _cdn: common::Server,
    _torbox: TorBoxMock,
}

impl Setup {
    fn api(&self) -> SocketAddr {
        self.http.addr()
    }
}

fn setup(cache: bool, before: impl FnOnce(&std::path::Path)) -> Setup {
    let padded = Arc::new(Padded(std::fs::read(data("clip.mkv")).unwrap()));
    let cdn = common::serve(padded.clone(), common::Mood::KeepAlive);
    let tb = TorBoxMock::start(cdn.url.clone());
    let lib = Library::new();
    lib.add("clip.mkv", LOCAL);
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
    before(&state);
    let t = tb.addr;
    let st = state.clone();
    let core = lib.serve_with(move |c: &mut Config| {
        c.state = Some(st);
        c.torbox_key = Some("made-up-torbox-key".into());
        c.torbox_api_base = Some(format!("http://{t}"));
        c.cache = CacheSettings {
            enabled: cache,
            // How full the disk is that the tests run on mustn't matter.
            min_free_bytes: 0,
            ..CacheSettings::default()
        };
    });
    let http = serve_http(&core);
    Setup {
        lib,
        core,
        http,
        state,
        padded,
        _cdn: cdn,
        _torbox: tb,
    }
}

fn opts(key: &str) -> HttpOptions {
    HttpOptions {
        headers: vec![("Authorization".into(), format!("Bearer {key}"))],
        ..HttpOptions::default()
    }
}

/// The cloud-only film's v1 item, from the film grid.
fn cloud_film(s: &Setup) -> Value {
    let movies = get(s.api(), "/api/v1/movies", Some(KEY)).json();
    movies
        .get("items")
        .unwrap()
        .arr()
        .iter()
        .find(|v| v.s("source") == "torbox")
        .cloned()
        .unwrap_or_else(|| panic!("no TorBox film: {}", movies.to_json()))
}

fn wait_until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn torbox_progress_lands_in_the_v2_library_and_never_in_watch_json() {
    let film = path_id(LOCAL);
    // A v1 install's progress: brought in at start, and the file left exactly as it was.
    let v1 =
        format!(r#"{{"{film}":{{"pos":300000,"dur":6000000,"watched":false,"at":1700000000}}}}"#);
    let s = setup(true, |state| touch(state, "watch.json", v1.as_bytes()));
    let a = s.api();

    // The cloud-only film is listed with a lasting v2 id; the copy of the library film isn't
    // listed twice.
    let item = cloud_film(&s);
    let id = item.s("id").to_string();
    assert!(id.starts_with("cloud_"), "{}", item.to_json());
    assert_eq!(item.s("title"), "Made Up Film");
    let movies = get(a, "/api/v1/movies", Some(KEY)).json();
    let titles: Vec<&str> = movies
        .get("items")
        .unwrap()
        .arr()
        .iter()
        .map(|v| v.s("title"))
        .collect();
    assert_eq!(
        titles.iter().filter(|t| **t == "A Film").count(),
        1,
        "{titles:?}"
    );

    // v1 progress came in.
    let page = get(a, &format!("/api/v1/item/{film}"), Some(KEY)).json();
    assert_eq!(
        page.get("item").unwrap().get("watch").unwrap().n("pos"),
        300000.0
    );

    // TorBox progress: no longer a 404, and it shows up in Continue Watching.
    let body = format!(r#"{{"id":"{id}","pos":600000,"dur":6000000}}"#);
    let r = post_json(a, "/api/v1/progress", Some(KEY), &body);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json().n("pos"), 600000.0);
    let home = get(a, "/api/v1/home", Some(KEY)).json();
    let cont = home.get("continue").unwrap().arr();
    assert_eq!(cont[0].s("id"), id, "{}", home.to_json());
    assert_eq!(cont[0].get("watch").unwrap().n("pos"), 600000.0);
    assert!(cont.iter().any(|v| v.s("id") == film));
    // Its page carries the progress too.
    let page = get(a, &format!("/api/v1/item/{id}"), Some(KEY)).json();
    assert_eq!(
        page.get("item").unwrap().get("watch").unwrap().n("pos"),
        600000.0
    );
    // The old per-upload id still works for reports.
    let r = post_json(
        a,
        "/api/v1/progress",
        Some(KEY),
        r#"{"id":"tb_7_3","pos":900000,"dur":6000000}"#,
    );
    assert_eq!(r.status, 200, "{}", r.text());
    // Library films too, and marking by hand.
    let r = post_json(
        a,
        "/api/v1/progress",
        Some(KEY),
        &format!(r#"{{"id":"{film}","pos":0,"dur":6000000,"ended":true}}"#),
    );
    assert_eq!(r.json().get("watched").unwrap().bool(), Some(true));
    let r = post_json(
        a,
        "/api/v1/watched",
        Some(KEY),
        &format!(r#"{{"id":"{id}","watched":true}}"#),
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let w = r.json();
    let w = w.get("item").unwrap().get("watch").unwrap();
    assert_eq!(w.get("watched").unwrap().bool(), Some(true));

    s.core.shutdown();
    // All of it is in the v2 library...
    let db = server::library::Library::open(&s.state.join("v2")).unwrap();
    for id in [id.as_str(), "tb_7_3", &film] {
        assert!(db.latest_progress(id).unwrap().unwrap().watched, "{id}");
    }
    // ...and the v1 file is just as it was.
    assert_eq!(
        std::fs::read_to_string(s.state.join("watch.json")).unwrap(),
        v1
    );
    assert!(!s.state.join("thumbs").exists());
    drop(s.lib);
}

/// Every id of a film finds the same place: the copy in the library once there is one, else
/// TorBox. TorBox's exact place always means TorBox.
#[test]
fn a_copy_on_this_disk_goes_before_torbox() {
    use server::playing::films::Place;
    let s = setup(true, |_| {});
    let app = s.core.app();
    let id = cloud_film(&s).s("id").to_string();
    let Place::TorBox { torrent, file } = app.place(&id).unwrap() else {
        panic!("only TorBox has it");
    };
    let (tb, exact) = (
        format!("tb_{torrent}_{file}"),
        format!("torbox/{torrent}/{file}"),
    );
    let at_torbox = Place::TorBox { torrent, file };
    for what in [&id, &tb, &exact] {
        assert_eq!(app.place(what).unwrap(), at_torbox, "{what}");
    }

    // A copy arrives.
    let rel = "Movies/Kept Film (2021)/Kept Film (2021).mkv";
    s.lib.add("clip.mkv", rel);
    let path = s.lib.root.join(rel);
    let film = app.library.by_app_id(&id).unwrap().unwrap().file;
    app.library
        .promote_file_to_local_permanent(&film.unwrap().id, path.to_str().unwrap(), rel)
        .unwrap();
    let here = Place::Disk(path.canonicalize().unwrap());
    for what in [&id, &tb, rel] {
        assert_eq!(app.place(what).unwrap(), here, "{what}");
    }
    assert_eq!(app.place(&exact).unwrap(), at_torbox);
    let r = get(s.api(), &format!("/api/v1/stream/{id}?dl=1"), Some(KEY));
    assert!(r.status == 200 && r.body == std::fs::read(data("clip.mkv")).unwrap());

    // An id is never a path, and nothing outside the library has a place.
    assert_eq!(app.place_of_id(rel), None);
    for bad in ["../outside.mkv", "cloud_nothing", "Movies"] {
        assert!(
            matches!(app.place(bad), Err(shared::Error::Refused(_))),
            "{bad}"
        );
    }
}

/// An app may still have a copy open that was swapped for another since.
#[test]
fn a_deleted_copys_id_plays_the_other_copy() {
    use server::playing::films::Place;
    let s = setup(true, |_| {});
    let app = s.core.app();
    let film = cloud_film(&s);
    let id = film.s("id").to_string();
    let Place::TorBox { torrent, .. } = app.place(&id).unwrap() else {
        panic!("only TorBox has it");
    };
    let name = format!("{} ({})", film.s("title"), film.n("year") as i64);
    let rel = format!("Movies/{name}/{name}.mkv");
    s.lib.add("clip.mkv", &rel);
    let here = Place::Disk(s.lib.root.join(&rel).canonicalize().unwrap());
    wait_until("both copies", 10, || {
        assert!(app.place(&path_id(&rel)).is_ok());
        app.library.copies_for_app(None, &id).unwrap().len() == 2
    });
    assert_ne!(app.place(&id).unwrap(), here);

    app.library.prune_torbox_torrent(torrent).unwrap();
    assert_eq!(app.place(&id).unwrap(), here);
    // A download goes on with the same file or not at all.
    assert_eq!(app.place_of_id(&id), None);
}

/// Reads until the server says the film is gone.
fn is_told_it_is_gone(d: &mut ProtocolDemuxer) {
    let t = Instant::now();
    loop {
        match d.read() {
            Ok(_) => assert!(t.elapsed() < Duration::from_secs(10), "it plays on"),
            // The clip is so short that all of it was sent already.
            Err(shared::Error::Eof) => match d.seek(shared::Us(0)) {
                Ok(_) => {}
                Err(e) => {
                    assert!(e.to_string().contains("no such file"), "{e}");
                    return;
                }
            },
            Err(e) => {
                assert!(e.to_string().contains("server: no such file"), "{e}");
                return;
            }
        }
    }
}

#[test]
fn a_deleted_film_stops_playing_and_takes_what_was_stored_along() {
    let s = setup(true, |_| {});
    let app = s.core.app();
    let id = cloud_film(&s).s("id").to_string();
    let film = app.library.by_app_id(&id).unwrap().unwrap().file.unwrap();
    // The other film in the account may have been looked into: what that left stays.
    let stored = server::torbox::cache_key(&format!("torbox:{HASH_A}:3:{CLOUD_SIZE}")).unwrap();
    let report = format!(r#"{{"id":"{id}","pos":600000,"dur":6000000}}"#);
    assert_eq!(
        post_json(s.api(), "/api/v1/progress", Some(KEY), &report).status,
        200
    );
    let cache = app.cache.as_ref().unwrap();
    let mut cloud = ProtocolDemuxer::open(&s.core.url(&id), opts(KEY)).unwrap();
    let mut local = ProtocolDemuxer::open(&s.core.url(LOCAL), opts(KEY)).unwrap();
    cloud.read().unwrap();
    local.read().unwrap();
    // Nothing is asked of this one: it is paused, or its page is open.
    let mut idle = ProtocolDemuxer::open(&s.core.url(&id), opts(KEY)).unwrap();
    wait_until("something stored", 10, || cache.cached_bytes(&stored) > 0);

    let gone = format!(r#"{{"id":"{id}"}}"#);
    let r = post_json(s.api(), "/api/library/delete", Some(ADMIN), &gone);
    assert_eq!(r.status, 200, "{}", r.text());
    is_told_it_is_gone(&mut cloud);
    is_told_it_is_gone(&mut idle);
    // Its viewers don't have to leave for its files to go.
    wait_until("its files gone", 10, || cache.cached_bytes(&stored) == 0);
    assert_eq!(app.activity.all_sessions().len(), 1, "the other plays on");
    let kept = app.library.watch_state("default", &film.edition_id);
    assert_eq!(kept.unwrap().unwrap().pos_ms, 600_000);

    let gone = format!(r#"{{"id":"{}"}}"#, path_id(LOCAL));
    let r = post_json(s.api(), "/api/library/delete", Some(ADMIN), &gone);
    assert_eq!(r.status, 200, "{}", r.text());
    is_told_it_is_gone(&mut local);
    wait_until("nobody watching", 5, || {
        app.activity.all_sessions().is_empty()
    });
}

#[test]
fn every_stream_holds_the_playback_gate() {
    let s = setup(true, |_| {});
    let app = s.core.app().clone();
    let cloud = cloud_film(&s).s("id").to_string();
    assert!(!app.activity.should_yield_background());

    // A library film over core://.
    let mut d = ProtocolDemuxer::open(&s.core.url(LOCAL), opts(KEY)).unwrap();
    let _ = d.read().unwrap();
    assert!(app.activity.is_playing() && app.activity.should_yield_background());
    assert!(!app.activity.active_sessions()[0].cloud);
    let p = s.core.playing();
    assert_eq!((p.len(), p[0].rel.as_str(), p[0].cloud), (1, LOCAL, false));
    assert_eq!(p[0].device.as_deref(), Some("d_tv"));
    drop(d);
    wait_until("the library stream let go", 5, || {
        !app.activity.is_playing()
    });

    // A TorBox film over core://, by its v2 id, through the cache.
    let mut d = ProtocolDemuxer::open(&s.core.url(&cloud), opts(KEY)).unwrap();
    for _ in 0..8 {
        d.read().unwrap();
    }
    assert!(app.activity.active_sessions()[0].cloud && app.activity.should_yield_background());
    let p = s.core.playing();
    assert_eq!((p.len(), p[0].cloud), (1, true), "{p:?}");
    assert_eq!(p[0].label, "Made Up Film");
    let sys = get(s.api(), "/api/system", Some(ADMIN)).json();
    assert_eq!(sys.n("playing"), 1.0);
    let playing = get(s.api(), "/api/playing", Some(ADMIN)).json();
    let row = &playing.get("playing").unwrap().arr()[0];
    assert_eq!(
        (row.s("title"), row.s("source")),
        ("Made Up Film", "torbox")
    );
    let status = get(s.api(), "/api/v2/cache", Some(ADMIN)).json();
    let sess = status.get("sessions").unwrap().arr();
    assert_eq!(sess[0].s("kind"), "cloud_core");
    assert!(sess[0].n("media_bytes") > 0.0, "{}", status.to_json());
    drop(d);
    wait_until("the cloud stream let go", 5, || !app.activity.is_playing());
    // What it read is on disk, under the v2 state folder.
    let cache_dir = s.state.join("v2/cache");
    assert!(cache_dir.read_dir().unwrap().any(|_| true));

    // A TorBox film over HTTP: registered while the body is being sent.
    let mut sock = TcpStream::connect(s.api()).unwrap();
    write!(
        sock,
        "GET /api/v1/stream/{cloud} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {KEY}\r\nConnection: close\r\n\r\n",
        s.api()
    )
    .unwrap();
    let mut head = [0u8; 512];
    let n = sock.read(&mut head).unwrap();
    assert!(String::from_utf8_lossy(&head[..n]).starts_with("HTTP/1.1 200"));
    wait_until("the HTTP stream registered", 5, || {
        app.activity.is_playing()
    });
    let sess = app.activity.active_sessions();
    assert_eq!(
        (sess[0].over, sess[0].cloud),
        (server::playing::activity::Over::Http, true)
    );
    // HTTP sessions don't claim a media byte count they can't know.
    let status = get(s.api(), "/api/v2/cache", Some(ADMIN)).json();
    let row = &status.get("sessions").unwrap().arr()[0];
    assert_eq!(row.s("kind"), "http");
    assert!(row.get("media_bytes").is_none(), "{}", status.to_json());
    assert!(app.activity.should_yield_background());
    drop(sock);
    wait_until("the HTTP stream let go", 10, || !app.activity.is_playing());

    // Byte ranges of the cloud file come back exact, through the cache.
    let r = request(
        s.api(),
        "GET",
        &format!("/api/v1/stream/{cloud}"),
        &[
            ("Authorization", &format!("Bearer {KEY}")),
            ("Range", "bytes=1000-200999"),
        ],
        b"",
    );
    assert_eq!(r.status, 206);
    assert_eq!(
        r.header("content-range"),
        Some(format!("bytes 1000-200999/{CLOUD_SIZE}").as_str())
    );
    assert!(r.body == s.padded.bytes(1000, 200_999));
    // The HTTP plays are in diagnostics as one record: requests folded, downloads left out.
    let d = get(s.api(), "/api/v2/journal/plays", Some(ADMIN)).json();
    let http: Vec<Value> = d
        .get("engine_only")
        .unwrap()
        .arr()
        .iter()
        .filter(|e| e.s("kind") == "http")
        .cloned()
        .collect();
    assert_eq!(http.len(), 1, "{}", d.to_json());
    assert_eq!(http[0].s("device"), "d_tv");
    assert_eq!(http[0].n("requests"), 2.0, "{}", d.to_json());
    assert!(http[0].n("bytes_asked") >= 200_000.0);
    assert_eq!(http[0].s("path"), format!("api/v1/stream/{cloud}"));
    drop(s.lib);
}

#[test]
fn v2_title_cache_and_edition_merge() {
    let s = setup(true, |_| {});
    let a = s.api();
    let _ = cloud_film(&s); // the TorBox account is in the library

    // The v2 surface is the management site's: player keys don't get in.
    for path in ["/api/v2/library", "/api/v2/cache", "/api/v2/title/x"] {
        assert_eq!(get(a, path, Some(KEY)).status, 403, "{path}");
    }
    let lib = get(a, "/api/v2/library", Some(ADMIN)).json();
    let film = lib
        .get("titles")
        .unwrap()
        .arr()
        .iter()
        .find(|t| t.s("title") == "A Film")
        .cloned()
        .unwrap_or_else(|| panic!("{}", lib.to_json()));
    // The library copy and the TorBox copy: one title, two editions, never merged on a guess.
    assert_eq!(film.n("editions"), 2.0, "{}", film.to_json());
    let tid = film.s("id").to_string();
    let t = get(a, &format!("/api/v2/title/{tid}"), Some(ADMIN)).json();
    let t = t.get("title").unwrap();
    let eds = t.get("editions").unwrap().arr();
    assert_eq!(eds.len(), 2);
    let best = |e: &Value| e.get("files").unwrap().arr()[0].s("best").to_string();
    let keep = eds.iter().find(|e| best(e) == "local_permanent").unwrap();
    let absorb = eds.iter().find(|e| best(e) == "torbox_remote").unwrap();
    assert_eq!(
        get(a, "/api/v2/title/t0000000000000000", Some(ADMIN)).status,
        404
    );

    // Merging needs an admin.
    let body = format!(
        r#"{{"keep_edition_id":"{}","absorb_edition_id":"{}"}}"#,
        keep.s("id"),
        absorb.s("id")
    );
    assert_eq!(
        post_json(a, "/api/v2/editions/merge", Some(KEY), &body).status,
        403
    );
    let r = post_json(a, "/api/v2/editions/merge", Some(ADMIN), &body);
    assert_eq!(r.status, 200, "{}", r.text());
    let merged = r.json();
    let eds = merged.get("title").unwrap().get("editions").unwrap().arr();
    assert_eq!(eds.len(), 1);
    assert_eq!(eds[0].get("files").unwrap().arr().len(), 2);
    assert_eq!(
        post_json(a, "/api/v2/editions/merge", Some(ADMIN), "{}").status,
        400
    );

    // And split back out, then made the default.
    let tb_file = eds[0]
        .get("files")
        .unwrap()
        .arr()
        .iter()
        .find(|f| f.s("best") == "torbox_remote")
        .unwrap()
        .s("id")
        .to_string();
    let r = post_json(
        a,
        "/api/v2/editions/split",
        Some(ADMIN),
        &format!(r#"{{"file_id":"{tb_file}","label":"WEB-DL"}}"#),
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let split = r.json();
    let eds = split.get("title").unwrap().get("editions").unwrap().arr();
    assert_eq!(eds.len(), 2);
    let web = eds.iter().find(|e| e.s("label") == "WEB-DL").unwrap();
    let r = post_json(
        a,
        "/api/v2/editions/default",
        Some(ADMIN),
        &format!(r#"{{"title_id":"{tid}","edition_id":"{}"}}"#, web.s("id")),
    );
    assert_eq!(r.status, 200, "{}", r.text());

    // The cache: on, under the v2 folder, nothing playing.
    let c = get(a, "/api/v2/cache", Some(ADMIN)).json();
    assert_eq!(c.get("enabled").unwrap().bool(), Some(true));
    assert_eq!(c.n("max_bytes"), (40u64 << 30) as f64);
    assert_eq!(c.n("min_free_bytes"), 0.0);
    assert!(c.get("disk_ok").is_some() && c.get("punch_hole_supported").is_some());
    assert_eq!(c.get("playing").unwrap().bool(), Some(false));
    assert!(c.get("sessions").unwrap().arr().is_empty());
    drop(s.lib);
}

#[test]
fn cache_switched_off_still_plays_straight_from_torbox() {
    let s = setup(false, |_| {});
    assert!(s.core.app().cache.is_none());
    let c = get(s.api(), "/api/v2/cache", Some(ADMIN)).json();
    assert_eq!(c.get("enabled").unwrap().bool(), Some(false));
    let cloud = cloud_film(&s).s("id").to_string();

    // core:// plays.
    let mut d = ProtocolDemuxer::open(&s.core.url(&cloud), opts(KEY)).unwrap();
    for _ in 0..8 {
        d.read().unwrap();
    }
    assert!(s.core.app().activity.active_sessions()[0].cloud);
    drop(d);
    // HTTP ranges come back exact.
    let r = request(
        s.api(),
        "GET",
        &format!("/api/v1/stream/{cloud}"),
        &[
            ("Authorization", &format!("Bearer {KEY}")),
            ("Range", "bytes=0-65535"),
        ],
        b"",
    );
    assert_eq!(r.status, 206);
    assert!(r.body == s.padded.bytes(0, 65_535));
    // Nothing was cached anywhere.
    assert!(!s.state.join("v2/cache").exists());
    drop(s.lib);
}

/// The worker makes strips for library films and, through the cache, for indexed TorBox
/// films; the apps get them, and the worker stands aside while anything plays.
/// The server starts again while the internet is out: TorBox can't even say what it has.
#[test]
fn a_film_saved_here_plays_while_torbox_is_out_of_reach() {
    let s = setup(true, |_| {});
    let id = cloud_film(&s).s("id").to_string();
    let read = |d: &mut ProtocolDemuxer| -> Vec<(shared::Us, usize)> {
        let some = (0..50).map(|_| d.read().unwrap());
        some.map(|p| (p.pts, p.data.len())).collect()
    };
    let mut d = ProtocolDemuxer::open(&s.core.url(&id), opts(KEY)).unwrap();
    let before = read(&mut d);
    // Its index stands in the second piece, and only a piece that has all arrived is kept.
    let app = s.core.app();
    let place = app.place(&id).unwrap();
    let all = app.open(&place, shared::bytes::Who::Watching).unwrap();
    let (mut at, mut buf) = (0, vec![0; 64 << 10]);
    while at < 2 * (256 << 10) {
        at += all.src.read_at(at, &mut buf).unwrap() as u64;
    }
    drop(all);
    drop(d);
    wait_until("the film let go", 5, || {
        s.core.app().activity.all_sessions().is_empty()
    });
    let key = server::torbox::cache_key(&format!("torbox:{HASH_A}:3:{CLOUD_SIZE}")).unwrap();
    let cache = s.core.app().cache.clone().unwrap();
    assert!(cache.wait_closed(&key, Duration::from_secs(5)));
    s.http.shutdown();
    s.core.shutdown();

    let state = s.state.clone();
    let core = s.lib.serve_with(move |c: &mut Config| {
        c.state = Some(state);
        c.torbox_key = Some("made-up-torbox-key".into());
        c.torbox_api_base = Some("http://127.0.0.1:1".into());
        c.cache = CacheSettings {
            min_free_bytes: 0,
            ..CacheSettings::default()
        };
    });
    let mut d = ProtocolDemuxer::open(&core.url(&id), opts(KEY)).unwrap();
    assert_eq!(read(&mut d), before);
}

#[test]
fn scrub_strips_for_library_and_cloud_files() {
    let _ffmpeg = util::uses_ffmpeg();
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("no ffmpeg: skipped");
        return;
    }
    let s = setup(true, |_| {});
    let a = s.api();
    let app = s.core.app().clone();
    let cloud = cloud_film(&s).s("id").to_string();

    // Something plays: nothing is made.
    let playing =
        app.activity
            .register(server::playing::activity::Over::Http, false, "x", "x", None);
    assert_eq!(make_missing(&app, &app.activity.yield_check()), 0);
    drop(playing);

    // The library film and both TorBox films (one is a copy of the library film).
    assert_eq!(make_missing(&app, &app.activity.yield_check()), 3);
    let strips = s.state.join("v2/thumbs");
    assert_eq!(strips.read_dir().unwrap().count(), 3);
    for id in [path_id(LOCAL), cloud.clone()] {
        let v2 = get(a, &format!("/api/v1/thumbs/{id}?v=2"), Some(KEY));
        assert_eq!((v2.status, &v2.body[..4]), (200, &b"MCT2"[..]), "{id}");
        let page = get(a, &format!("/api/v1/item/{id}"), Some(KEY)).json();
        assert_eq!(page.get("item").unwrap().n("thumbs"), 3.0, "{id}");
    }
    // Done once: the next pass has nothing to do.
    assert_eq!(make_missing(&app, &|| false), 0);
    drop(s.lib);
}

/// Asks for the film TorBox holds as 7/3 to be kept, and gives back the job's id.
fn keep(s: &Setup) -> String {
    let ask = r#"{"torrent_id":7,"file_id":3,"kind":"movie","title":"Made Up Film","year":2021}"#;
    let r = post_json(s.api(), "/api/torbox/download", Some(ADMIN), ask);
    assert_eq!(r.status, 200, "{}", r.text());
    r.json().get("job").unwrap().s("id").to_string()
}

#[test]
fn a_kept_film_is_the_same_film_once_it_is_in_the_library() {
    let s = setup(true, |_| {});
    let app = s.core.app();
    let id = cloud_film(&s).s("id").to_string();
    let before = app.library.by_app_id(&id).unwrap().unwrap().file;
    let before = before.unwrap().id;
    let body = format!(r#"{{"id":"{id}","pos":600000,"dur":6000000}}"#);
    post_json(s.api(), "/api/v1/progress", Some(KEY), &body);

    let job = keep(&s);
    assert_eq!(keep(&s), job, "asked twice, kept once");
    let of = || app.jobs.list().into_iter().find(|j| j.id == job).unwrap();
    // Paused, it waits; then it goes on. While somebody has it open it doesn't leave.
    app.carry_on_saving();
    let act = |what: &str| {
        let r = post_json(
            s.api(),
            &format!("/api/jobs/{job}/{what}"),
            Some(ADMIN),
            "{}",
        );
        assert_eq!(r.status, 200, "{}", r.text());
    };
    act("pause");
    app.carry_on_saving();
    assert_eq!(of().state, State::Paused);
    act("resume");
    let place = app.place("torbox/7/3").unwrap();
    let watching = app.open(&place, shared::bytes::Who::Watching).unwrap();
    let whole = || {
        app.carry_on_saving();
        of().here == CLOUD_SIZE
    };
    wait_until("all of it", 60, whole);
    app.carry_on_saving();
    assert_eq!(of().state, State::Downloading);
    drop(watching);
    wait_until("it is in the library", 20, || app.carry_on_saving());

    let done = of();
    assert_eq!(done.state, State::Done);
    let file = s.lib.root.join(&done.placed);
    assert!(std::fs::read(&file).unwrap() == s.padded.bytes(0, CLOUD_SIZE - 1));
    assert!(!s.lib.root.join(".incoming").join(&job).exists());
    // The same film, on this disk now, where they were in it.
    let now = app.library.by_app_id(&path_id(&done.placed)).unwrap();
    assert_eq!(now.unwrap().file.unwrap().id, before);
    let canon = file.canonicalize().unwrap();
    assert_eq!(app.place(&id).unwrap(), Place::Disk(canon));
    let page = get(s.api(), &format!("/api/v1/item/{id}"), Some(KEY)).json();
    let watch = page.get("item").unwrap().get("watch").unwrap();
    assert_eq!(watch.n("pos"), 600000.0, "{}", page.to_json());
    let movies = get(s.api(), "/api/v1/movies", Some(KEY)).json();
    let items = movies.get("items").unwrap().arr();
    let same = items.iter().filter(|v| v.s("title") == "Made Up Film");
    assert_eq!(same.count(), 1);
}

#[test]
fn a_cancelled_keep_leaves_nothing_behind() {
    let s = setup(true, |_| {});
    let app = s.core.app();
    let job = keep(&s);
    app.carry_on_saving();
    let r = post_json(
        s.api(),
        &format!("/api/jobs/{job}/cancel"),
        Some(ADMIN),
        "{}",
    );
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(!app.carry_on_saving());
    assert_eq!(app.jobs.list()[0].state, State::Cancelled);
    assert!(!s.lib.root.join(".incoming").join(&job).exists());
}

fn audit_post(s: &Setup, id: &str, pos: i64) -> Value {
    let body = format!(r#"{{"id":"{id}","pos":{pos},"dur":6000000,"session":"audit","seq":1}}"#);
    let r = post_json(s.api(), "/api/v1/progress", Some(KEY), &body);
    assert_eq!(r.status, 200);
    r.json()
}

#[test]
fn audit_edition_resume() {
    let s = setup(true, |_| {});
    let _ = cloud_film(&s);
    let db = &s.core.app().library;
    let l = db.by_app_id(&path_id(LOCAL)).unwrap().unwrap();
    let t = db.by_app_id("tb_8_3").unwrap().unwrap();
    assert_eq!(l.title.id, t.title.id);
    assert_ne!(l.edition, t.edition);
    audit_post(&s, &path_id(LOCAL), 600000);
    let v = get(s.api(), "/api/v1/item/tb_8_3", Some(KEY)).json();
    assert!(db
        .watch_state("default", &t.edition.unwrap().id)
        .unwrap()
        .is_none());
    let item = v.get("item").unwrap();
    assert_eq!(
        item.get("watch").map_or(0., |w| w.n("pos")),
        600000.,
        "another copy lost the title's place, item={}",
        item.to_json()
    );
}

#[test]
fn audit_edition_default() {
    let s = setup(true, |_| {});
    let _ = cloud_film(&s);
    let db = &s.core.app().library;
    let t = db.by_app_id("tb_8_3").unwrap().unwrap();
    db.set_default_edition(&t.edition.unwrap().id).unwrap();
    let expected = db.app_id_of(Some("default"), &t.title.id).unwrap();
    assert!(expected.starts_with("cloud_"));
    let grid = get(s.api(), "/api/v1/movies", Some(KEY)).json();
    let item = grid
        .get("items")
        .unwrap()
        .arr()
        .iter()
        .find(|v| v.s("title") == "A Film")
        .unwrap();
    assert_eq!(item.s("id"), expected, "grid ignored admin default");
}

#[test]
fn audit_delete_profile() {
    let s = setup(true, |_| {});
    let app = s.core.app();
    let id = app.profiles.create("Morgan").unwrap().id;
    let file = s.state.join(format!("watch-{id}.json"));
    std::fs::write(&file, b"{}").unwrap();
    app.library
        .report_progress(
            &id,
            &path_id(LOCAL),
            &server::library::Report {
                pos_ms: 90000,
                dur_ms: 600000,
                order: Some(("sess".to_string(), 5)),
                ..Default::default()
            },
        )
        .unwrap();
    app.profiles.delete(&id).unwrap();
    let db = rusqlite::Connection::open(s.state.join("v2/library.db")).unwrap();
    let count = |table: &str| {
        db.query_row(
            &format!("select count(*) from {table} where profile_id=?1"),
            [&id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(
        (
            file.exists(),
            count("watch_state"),
            count("watch_sequences")
        ),
        (true, 0, 0),
        "v1 preserved, v2 states, v2 sequences"
    );
}

#[test]
fn audit_v1_replay() {
    let id = path_id(LOCAL);
    // A rewatch the old server had saved as both watched and part-way, and an empty entry.
    let v1 = format!(
        r#"{{"{id}":{{"pos":900000,"dur":6000000,"watched":true,"at":1700000000,"sequences":{{"audit":5}}}},"cccccccccccc":null}}"#
    );
    let s = setup(true, |state| touch(state, "watch.json", v1.as_bytes()));
    assert_eq!(
        s.core
            .app()
            .library
            .latest_progress(&id)
            .unwrap()
            .unwrap()
            .pos_ms,
        900000
    );
    assert_eq!(
        audit_post(&s, &id, 300000).n("pos"),
        900000.,
        "older sequence accepted after migration"
    );
}

#[test]
fn a_replacement_keeps_progress_before_and_after_its_cut_is_confirmed() {
    let s = setup(true, |_| {});
    let a = s.api();
    let app = s.core.app();
    let id = path_id(LOCAL);
    let item = || get(a, &format!("/api/v1/item/{id}"), Some(KEY)).json();
    let report = |session: &str, at: i64, pos: i64| {
        let body = format!(
            r#"{{"id":"{id}","pos":{pos},"dur":6000000,"session":"{session}","seq":1,"at":{at}}}"#
        );
        let r = post_json(a, "/api/v1/progress", Some(KEY), &body);
        assert_eq!(r.status, 200, "{}", r.text());
    };
    let other = app.profiles.create("Morgan").unwrap().id;
    app.library
        .report_progress(
            &other,
            &id,
            &server::library::Report {
                ended: true,
                ..Default::default()
            },
        )
        .unwrap();
    report("mac", 100, 600000);
    let old = item();
    let old = old.get("item").unwrap();
    s.lib.add("dual.mkv", LOCAL);
    app.refresh(true);
    let new = item();
    let new = new.get("item").unwrap();
    assert_eq!(old.s("title_id"), new.s("title_id"));
    assert_ne!(old.s("edition_id"), new.s("edition_id"));
    assert_eq!(new.get("watch").unwrap().n("pos"), 600000.0);

    let body = format!(
        r#"{{"keep_edition_id":"{}","absorb_edition_id":"{}"}}"#,
        new.s("edition_id"),
        old.s("edition_id")
    );
    let r = post_json(a, "/api/v2/editions/merge", Some(ADMIN), &body);
    assert_eq!(r.status, 200, "{}", r.text());
    let position = || item().get("item").unwrap().get("watch").unwrap().n("pos");
    assert_eq!(position(), 600000.0);
    report("tv", 300, 300000);
    report("offline", 200, 900000);
    assert_eq!(position(), 300000.0, "an older retry undid a TV rewind");
    let watched = app
        .library
        .item_for_app(Some(&other), &id)
        .unwrap()
        .unwrap();
    assert_eq!(
        watched.get("watch").unwrap().get("watched").unwrap().bool(),
        Some(true)
    );
}

#[test]
fn audit_replaced_file() {
    let s = setup(true, |_| {});
    let app = s.core.app();
    let id = path_id(LOCAL);
    let file = || app.library.by_app_id(&id).unwrap().unwrap().file.unwrap();
    let old = file();
    let saved = strip_path(&s.state.join("v2"), &old.id);
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(&saved, b"old strip marker").unwrap();
    app.library.set_thumb_count(&old.id, 123).unwrap();
    s.lib.add("dual.mkv", LOCAL);
    app.refresh(true);
    let new = file();
    assert_ne!(old.size_bytes, new.size_bytes);
    let r = get(s.api(), &format!("/api/v1/thumbs/{id}?v=2"), Some(KEY));
    assert!(
        !(r.status == 200 && r.body == b"old strip marker"),
        "old strip served, file id unchanged={}, thumb count={}, sizes {} -> {}",
        old.id == new.id,
        new.thumb_count,
        old.size_bytes,
        new.size_bytes
    );
}

#[test]
fn audit_unwritable_db() {
    let s = setup(true, |state| {
        touch(state, "v2/library.db", b"unreadable database")
    });
    let id = path_id(LOCAL);
    let r = post_json(
        s.api(),
        "/api/v1/progress",
        Some(KEY),
        &format!(r#"{{"id":"{id}","pos":600000,"dur":6000000}}"#),
    );
    assert_eq!(
        r.status,
        503,
        "memory-only progress acknowledged as saved: {}",
        r.text()
    );
}

fn audit_show(s: &Setup, local: bool) -> Value {
    if local {
        s.lib.add(
            "clip.mkv",
            "TV Shows/Moss Garden (2019)/Season 01/Moss Garden - S01E01.mkv",
        );
        s.core.app().refresh(true);
    }
    let _ = cloud_film(s);
    let t = server::torbox::Torrent {
        id: 22,
        hash: "aa4455".into(),
        name: "Moss.Garden.S01.1080p".into(),
        size: CLOUD_SIZE,
        progress: 1.,
        state: "cached".into(),
        cached: true,
        ready: true,
        files: vec![server::torbox::TorrentFile {
            id: 4,
            name: "Moss.Garden.S01E02.mkv".into(),
            short_name: "Moss.Garden.S01E02.mkv".into(),
            size: CLOUD_SIZE,
            is_video: true,
        }],
    };
    let db = &s.core.app().library;
    db.sync_torbox_torrents(&[t], &Default::default()).unwrap();
    let shows = db.shelf(Some("default"), TitleKind::Show).unwrap();
    assert_eq!(shows.len(), 1);
    assert_eq!(shows[0].n("count"), if local { 2. } else { 1. });
    let grid = get(s.api(), "/api/v1/shows", Some(KEY)).json();
    let items = grid.get("items").unwrap().arr();
    assert_eq!(items.len(), 1);
    items[0].clone()
}
#[test]
fn audit_mixed_show() {
    let s = setup(true, |_| {});
    let show = audit_show(&s, true);
    assert_eq!(show.n("count"), 2., "{}", show.to_json());
    let search = get(s.api(), "/api/v1/search?q=moss", Some(KEY)).json();
    assert_eq!(
        search.get("items").unwrap().arr(),
        std::slice::from_ref(&show)
    );
    let details = |id: &str| get(s.api(), &format!("/api/v1/item/{id}"), Some(KEY)).json();
    let page = details(show.s("id"));
    let seasons = page.get("item").unwrap().get("seasons").unwrap().arr();
    let episodes = seasons[0].get("episodes").unwrap().arr();
    assert_eq!(episodes.len(), 2);
    assert_eq!(episodes[0].s("source"), "local");
    assert_eq!(episodes[1].s("source"), "torbox");
    let season = details(seasons[0].s("id"));
    assert_eq!(season.get("up_next").unwrap().s("id"), episodes[0].s("id"));
    let next = details(episodes[0].s("id"));
    assert_eq!(next.get("next").unwrap().s("id"), episodes[1].s("id"));
}
#[test]
fn audit_cloud_show() {
    let s = setup(true, |_| {});
    let show = audit_show(&s, false);
    assert_eq!(show.s("source"), "torbox", "{}", show.to_json());
}

#[test]
fn audit_cache_ownership() {
    use shared::bytes::{ByteSource, HttpOptions, Who};
    use streaming::{CacheKey, Streamer, StreamerConfig};
    let lib = Library::new();
    let dir = lib.dir.join("shared");
    touch(&dir, "notes.map", b"user map");
    touch(&dir, "archive.data", &vec![42; 524288]);
    let m = Streamer::new(StreamerConfig {
        max_bytes: 524288,
        min_free_bytes: 0,
        ..StreamerConfig::new(&dir)
    });
    let cdn = common::serve(Arc::new(vec![9u8; 524288]), common::Mood::Good);
    let key = CacheKey::new("audit", 524288);
    let file = m
        .open(key.clone(), &cdn.url, HttpOptions::default())
        .unwrap();
    let src = file.reader(Who::Looking);
    assert!(src.read_at(0, &mut [0u8; 1024]).unwrap() > 0);
    drop((src, file));
    assert!(m.wait_closed(&key, Duration::from_secs(3)));
    assert_eq!(
        (
            dir.join("notes.map").exists(),
            dir.join("archive.data").exists()
        ),
        (true, true),
        "unrelated .map and .data survival"
    );
}

#[test]
fn audit_cache_throughput() {
    use shared::bytes::{ByteSource, HttpOptions, Who};
    use streaming::{CacheKey, Streamer, StreamerConfig};
    let lib = Library::new();
    let m = Streamer::new(StreamerConfig {
        min_free_bytes: 0,
        ..StreamerConfig::new(lib.dir.join("speed"))
    });
    let pattern = Arc::new(common::pattern(48 << 20));
    let cdn = common::serve(pattern.clone(), common::Mood::Trickles(9_000_000));
    let key = CacheKey::new("speed", pattern.len() as u64);
    let file = m
        .open(key.clone(), &cdn.url, HttpOptions::default())
        .unwrap();
    let src = file.reader(Who::Watching);
    let start = Instant::now();
    let mut off = 0;
    let mut block = vec![0u8; 65536];
    src.will_read(0);
    while off < 32 << 20 {
        let n = src.read_at(off as u64, &mut block).unwrap();
        assert!(n > 0);
        assert_eq!(&block[..n], &pattern[off..off + n]);
        off += n;
    }
    eprintln!(
        "32 MiB sequential, rate {:.2} Mbit/s, requests {}",
        (off as f64) * 8. / start.elapsed().as_secs_f64() / 1e6,
        cdn.asked.lock().unwrap().len()
    );
    drop(src);
    drop(file);
    assert!(m.wait_closed(&key, Duration::from_secs(5)));
    let count = cdn.asked.lock().unwrap().len();
    let file = m.open(key, &cdn.url, HttpOptions::default()).unwrap();
    let src = file.reader(Who::Looking);
    let start = Instant::now();
    for mib in [22usize, 4, 30, 8, 2, 21, 17, 26] {
        let x = mib << 20;
        let n = src.read_at(x as u64, &mut block).unwrap();
        assert_eq!(n, 65536);
        assert_eq!(&block[..n], &pattern[x..x + n]);
    }
    eprintln!(
        "Reopened, 8 x 64 KiB random disk reads {:?}, additional requests {}",
        start.elapsed(),
        cdn.asked.lock().unwrap().len() - count
    );
    let asked = cdn.asked.lock().unwrap();
    // Only what was read: a request for what comes after it may still be arriving from before.
    let again: Vec<u64> = asked[count..]
        .iter()
        .filter(|a| a.from < 32 << 20)
        .map(|a| a.from >> 18)
        .collect();
    assert!(again.is_empty(), "asked again from pieces {again:?}");
}

#[test]
fn audit_split_sequence() {
    let s = setup(true, |_| {});
    let _ = cloud_film(&s);
    let db = &s.core.app().library;
    let a = db.by_app_id(&path_id(LOCAL)).unwrap().unwrap();
    let b = db.by_app_id("tb_8_3").unwrap().unwrap();
    db.merge_editions(&a.edition.unwrap().id, &b.edition.unwrap().id)
        .unwrap();
    let report = |pos_ms, seq| {
        db.report_progress(
            "default",
            "tb_8_3",
            &server::library::Report {
                pos_ms,
                dur_ms: 6000000,
                order: Some(("audit".into(), seq)),
                ..Default::default()
            },
        )
        .unwrap()
        .pos_ms
    };
    assert_eq!(report(900000, 5), 900000);
    db.split_file_to_new_edition(&b.file.unwrap().id, "Different cut")
        .unwrap();
    assert_eq!(
        report(300000, 1),
        900000,
        "stale sequence after splitting an edition"
    );
}

#[test]
fn audit_first_refresh_outage() {
    let s = setup(true, |_| {});
    let cloud = cloud_film(&s);
    let title = cloud.s("title_id");
    s.core.shutdown();
    let core = s.lib.serve_with(|cfg| {
        cfg.state = Some(s.state.clone());
        cfg.torbox_key = Some("made-up-test-key".into());
        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        cfg.torbox_api_base = Some(format!("http://{}", unused.local_addr().unwrap()));
    });
    let on_the_shelf = || {
        let films = core.app().library.shelf(None, TitleKind::Movie);
        films.unwrap().iter().any(|f| f.s("title_id") == title)
    };
    assert!(on_the_shelf());
    let report = core.app().sync_torbox_library();
    assert!(
        on_the_shelf(),
        "outage committed as an empty library: {report:?}"
    );
}

#[test]
fn audit_duplicate_continue() {
    let s = setup(true, |_| {});
    let _ = cloud_film(&s);
    audit_post(&s, &path_id(LOCAL), 300000);
    std::thread::sleep(Duration::from_millis(10));
    audit_post(&s, "tb_8_3", 600000);
    let home = get(s.api(), "/api/v1/home", Some(KEY)).json();
    let row = home.get("continue").unwrap().arr();
    assert_eq!(
        row.iter().filter(|i| i.s("title") == "A Film").count(),
        1,
        "{}",
        home.get("continue").unwrap().to_json()
    );
}

#[test]
fn audit_real_strip_replacement() {
    let _ffmpeg = util::uses_ffmpeg();
    let s = setup(false, |_| {});
    let app = s.core.app();
    assert_eq!(make_missing(app, &|| false), 1);
    let id = path_id(LOCAL);
    let strip = || get(s.api(), &format!("/api/v1/thumbs/{id}?v=2"), Some(KEY)).body;
    let orig = strip();
    assert_eq!(&orig[..4], b"MCT2");
    s.lib.add("gap.mkv", LOCAL);
    app.refresh(true);
    let n = make_missing(app, &|| false);
    assert_eq!(n, 1);
    let replacement = strip();
    assert!(replacement.starts_with(b"MCT2"));
    assert!(
        replacement != orig,
        "actual MCT2 unchanged ({} bytes) after different clip replaced original, {n} regenerated",
        orig.len()
    );
}

#[test]
fn playback_defers_automatic_cloud_probes() {
    let s = setup(true, |_| {});
    let app = s.core.app();
    let playing = app.activity.register(
        server::playing::activity::Over::Protocol,
        false,
        LOCAL,
        "test",
        None,
    );
    let _ = cloud_film(&s);
    assert!(s._cdn.asked.lock().unwrap().is_empty());
    drop(playing);
    app.sync_torbox_library().unwrap();
    wait_until("idle cloud probe", 5, || {
        !s._cdn.asked.lock().unwrap().is_empty()
    });
}

#[test]
fn stale_cache_snapshot_is_not_shown_as_available() {
    let s = setup(false, |_| {});
    let item = cloud_film(&s);
    let app = s.core.app();
    let resolved = app.library.by_app_id(item.s("id")).unwrap().unwrap();
    let file = resolved.file.unwrap();
    app.library
        .upsert_sparse_cache(&file.id, "gone", file.size_bytes)
        .unwrap();
    let page = get(
        s.api(),
        &format!("/api/v2/title/{}", resolved.title.id),
        Some(ADMIN),
    )
    .json();
    let edition = &page.get("title").unwrap().get("editions").unwrap().arr()[0];
    let file = &edition.get("files").unwrap().arr()[0];
    assert_eq!(file.get("cache_coverage").and_then(Value::num), Some(0.0));
    let cached = file
        .get("locations")
        .unwrap()
        .arr()
        .iter()
        .find(|v| v.get("cached_bytes").is_some())
        .unwrap();
    assert_eq!(cached.get("available").and_then(Value::bool), Some(false));
}

#[test]
fn a_players_report_joins_the_servers_record_in_diagnostics() {
    use playback::player::{Event, Options, Phase, Player};
    use playback::sim::{SimConfig, SimPlatform};
    let s = setup(true, |_| {});
    let cloud = cloud_film(&s).s("id").to_string();
    let opts = Options {
        http: opts(KEY),
        ..Default::default()
    };
    let platform = Arc::new(SimPlatform::new(SimConfig::default()));
    let player = Player::open(&s.core.url(&cloud), platform, Arc::new(|_: Event| {}), opts);
    let until = Instant::now() + Duration::from_secs(10);
    while !player.report().contains("\"first_frame\"") {
        assert!(Instant::now() < until, "{}", player.report());
        assert_ne!(player.snapshot().phase, Some(Phase::Failed));
        std::thread::sleep(Duration::from_millis(20));
    }
    let report = |closing: bool| {
        if closing {
            player.mark_closed();
        }
        format!(
            r#"{{"attempt":"{}","platform":"test","app_version":"0","report":{}}}"#,
            player.attempt_id(),
            player.report()
        )
    };
    let r = post_json(s.api(), "/api/v1/diag", Some(KEY), &report(false));
    assert_eq!(r.status, 200, "{}", r.text());
    // Players may report; only the admin reads.
    assert_eq!(get(s.api(), "/api/v2/journal/plays", Some(KEY)).status, 403);
    let d = get(s.api(), "/api/v2/journal/plays", Some(ADMIN)).json();
    let live = d.get("live").unwrap().arr();
    assert_eq!(live.len(), 1, "{}", d.to_json());
    assert_eq!(live[0].s("device"), "d_tv");
    assert_eq!(live[0].get("client").unwrap().s("outcome"), "playing");
    let eng = live[0].get("engine").unwrap().arr();
    assert_eq!(eng.len(), 1, "{}", d.to_json());
    assert_eq!(
        (eng[0].s("kind"), eng[0].get("open").unwrap().bool()),
        ("cloud_core", Some(true))
    );
    assert!(eng[0].n("media_bytes_sent") > 0.0);
    assert!(eng[0].get("cached").is_some() && eng[0].get("source_ms").is_some());
    // Read through the disk cache: the origin's side, apart from the app's reconnects.
    assert_eq!(eng[0].get("cached").and_then(Value::bool), Some(true));
    let up = eng[0].get("upstream").expect("upstream figures");
    assert!(up.n("requests") >= 1.0, "{}", d.to_json());
    assert!(up.get("first_byte_ms").is_some(), "{}", d.to_json());
    assert_eq!(
        (up.n("timeouts"), up.n("fallbacks"), up.n("reconnects")),
        (0.0, 0.0, 0.0)
    );
    // The local command's view of the same.
    let v =
        server::journal::telling::ask_server(&s.api().to_string(), Some(ADMIN), "plays").unwrap();
    let text = server::journal::telling::summary(&v);
    assert!(text.starts_with("LIVE   test d_tv playing"), "{text}");
    assert!(text.contains("| engine cloud_core"), "{text}");
    assert!(
        server::journal::telling::ask_server(&s.api().to_string(), Some(KEY), "plays").is_err()
    );

    // Closing: the last report says how it ended, and the server closes its record.
    let last = report(true);
    drop(player);
    let r = post_json(s.api(), "/api/v1/diag", Some(KEY), &last);
    assert_eq!(r.status, 200);
    wait_until("the engine closed the connection", 5, || {
        let d = get(s.api(), "/api/v2/journal/plays", Some(ADMIN)).json();
        let recent = d.get("recent").unwrap().arr().to_vec();
        recent.len() == 1
            && recent[0].get("client").unwrap().s("outcome") == "closed"
            && recent[0].get("engine").unwrap().arr()[0]
                .get("open")
                .unwrap()
                .bool()
                == Some(false)
    });
    drop(s.lib);
}

#[test]
fn the_journal_is_admin_only_and_keeps_no_paths() {
    let s = setup(true, |_| {});
    let a = s.api();
    let health = "/api/v2/journal/health";
    assert_eq!(get(a, health, Some(KEY)).status, 403);
    let h = get(a, health, Some(ADMIN)).json();
    assert_eq!(h.get("enabled").unwrap().bool(), Some(true));
    assert_eq!(
        h.get("settings")
            .unwrap()
            .get("diagnostics")
            .unwrap()
            .bool(),
        Some(true)
    );

    // A finished attempt's diagnostics land in playback health, without a path.
    let rep = r#"{"attempt":"abcdef0123456789","platform":"tv","app_version":"9.9","report":{"outcome":"failed_start","cause":"unknown","path":"x"}}"#;
    assert_eq!(post_json(a, "/api/v1/diag", Some(KEY), rep).status, 200);
    s.core.app().journal.book.catch_up();
    let h = get(a, health, Some(ADMIN));
    assert!(!h.text().contains("\"x\""), "{}", h.text());
    let hj = h.json();
    let g = &hj.get("groups").unwrap().arr()[0];
    assert_eq!((g.s("platform"), g.s("source")), ("tv", "unknown"));
    assert_eq!(g.get("outcomes").unwrap().n("failed_start"), 1.0);

    assert_eq!(
        post_json(
            a,
            "/api/v2/journal/delete",
            Some(ADMIN),
            r#"{"what":"everything"}"#
        )
        .status,
        400
    );
    drop(s.lib);
}

#[test]
fn an_apps_crash_is_taken_from_a_paired_device_and_read_by_an_admin() {
    let s = setup(false, |_| {});
    let a = s.api();
    let crash = r#"{"id":"tv-1700000000000-42","at":1700000000,"platform":"tv","app_version":"2.1.2","system":"Made-up TV, Android 12","kind":"native_crash","message":"SIGSEGV","detail":"Thread core-video\n#00 pc 00001234 libcoreplayer.so"}"#;
    let tell = |body: &str| post_json(a, "/api/v1/crash", Some(KEY), body).status;
    assert_eq!((tell(crash), tell(crash)), (200, 200));
    assert_eq!(tell(r#"{"id":"x","kind":"nonsense"}"#), 400);
    let at = a.to_string();
    let v = server::journal::telling::ask_server(&at, Some(ADMIN), "crashes").unwrap();
    assert_eq!(v.get("crashes").unwrap().arr().len(), 1);
    let text = server::journal::telling::crashes(&v);
    assert!(
        text.contains("SIGSEGV") && text.contains("libcoreplayer.so"),
        "{text}"
    );
    let problems = get(a, "/api/v2/journal/problems", Some(ADMIN)).text();
    assert!(
        problems.contains("The TV app 2.1.2 crashed: SIGSEGV"),
        "{problems}"
    );
}

#[test]
fn an_attempt_that_went_quiet_is_kept_once_and_its_late_final_report_replaces_it() {
    let s = setup(true, |_| {});
    let a = s.api();
    let rep = |outcome: &str| {
        format!(
            r#"{{"attempt":"attempt-late-0001","platform":"tv","app_version":"3.1","path":"x",
            "report":{{"outcome":"{outcome}","age_ms":120000,"first_frame_ms":800,"stalls":1,
            "network_rate":3000000,"network_trouble":2,"buffer_ahead_ms":15000,
            "audio_path":"passthrough eac3"}}}}"#
        )
    };
    assert_eq!(
        post_json(a, "/api/v1/diag", Some(KEY), &rep("playing")).status,
        200
    );
    // Twenty missed reports later, with no server connection open: unfinished, once.
    let app = s.core.app();
    let later = Instant::now() + server::journal::plays::LOST_AFTER + Duration::from_secs(1);
    assert!(app.journal.write_lost(later));
    assert!(!app.journal.write_lost(later));
    app.journal.book.catch_up();
    let h = get(a, "/api/v2/journal/health", Some(ADMIN)).json();
    assert_eq!(h.n("unfinished"), 1.0, "{}", h.to_json());
    assert_eq!(h.n("write_failures"), 0.0);

    // The final report arrives late: one row, now final, never two.
    assert_eq!(
        post_json(a, "/api/v1/diag", Some(KEY), &rep("closed")).status,
        200
    );
    app.journal.book.catch_up();
    assert_eq!(get(a, "/api/v2/journal/attempts", Some(KEY)).status, 403);
    let v = get(a, "/api/v2/journal/attempts?days=7", Some(ADMIN)).json();
    let rows = v.get("attempts").unwrap().arr();
    assert_eq!(rows.len(), 1, "{}", v.to_json());
    let r = &rows[0];
    assert_eq!(
        (r.s("outcome"), r.s("attempt")),
        ("closed", "attempt-late-0001")
    );
    assert_eq!(r.get("final_report").unwrap().bool(), Some(true));
    assert_eq!(r.s("engine_version"), server::VERSION);
    assert_eq!(
        (
            r.n("network_rate"),
            r.n("network_trouble"),
            r.n("buffer_ahead_ms")
        ),
        (3_000_000.0, 2.0, 15_000.0)
    );
    assert_eq!(r.s("audio_path"), "passthrough eac3");
    // Not reported: left out, not 0.
    assert!(r.get("frames_dropped").is_none() && r.get("video_decoder").is_none());
    assert!(r.get("path").is_none() && !v.to_json().contains("\"x\""));
    let h = get(a, "/api/v2/journal/health", Some(ADMIN)).json();
    assert_eq!(h.n("unfinished"), 0.0);

    let r = post_json(
        a,
        "/api/v2/journal/delete",
        Some(ADMIN),
        r#"{"what":"diagnostics"}"#,
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let v = get(a, "/api/v2/journal/attempts", Some(ADMIN)).json();
    assert!(v.get("attempts").unwrap().arr().is_empty());
    drop(s.lib);
}

#[test]
fn a_played_cloud_film_gets_its_scrub_strip_without_another_download() {
    let s = setup(true, |_| {});
    let app = s.core.app().clone();
    let cloud = cloud_film(&s).s("id").to_string();
    let file_id = app.library.cloud_file(7, 3).unwrap().unwrap().file_id;
    let strip = s.state.join(format!("v2/thumbs/{file_id}.bin"));
    assert!(!strip.exists());

    // The server reads each film's header by itself; that is over first, and remembered.
    let known = s.state.join("v2/torbox-enrich.json");
    wait_until("both films looked into", 20, || {
        let known = std::fs::read_to_string(&known).unwrap_or_default();
        known.matches("\"media\"").count() == 2
    });

    // Watched through to the end of the clip.
    let mut d = ProtocolDemuxer::open(&s.core.url(&cloud), opts(KEY)).unwrap();
    let duration = d.info().duration.unwrap();
    while let Ok(p) = d.read() {
        if p.pts >= duration {
            break;
        }
    }
    drop(d);
    wait_until("the cloud stream let go", 5, || !app.activity.is_playing());
    // What was already asked for still arrives.
    let count = || s._cdn.asked.lock().unwrap().len();
    let mut asked = count();
    wait_until("nothing more was asked for", 20, || {
        std::thread::sleep(Duration::from_millis(300));
        std::mem::replace(&mut asked, count()) == count()
    });

    // The keyframes it read become the strip; nothing more is asked of the CDN.
    assert!(app.scrub.capture.flush(Duration::from_secs(60)));
    assert_eq!(count(), asked);
    let bin = std::fs::read(&strip).expect("a strip from playback");
    let src: shared::bytes::Source =
        Arc::new(shared::bytes::FileSource::open(data("clip.mkv").to_str().unwrap()).unwrap());
    let other = s.state.join("other");
    let end = making::make(src, &file_id, &other, making::BATCH, &|| false);
    let making::Outcome::Done { pictures, .. } = end else {
        panic!("{end:?}");
    };
    let want = std::fs::read(strip_path(&other, &file_id)).unwrap();
    assert!(bin == want);
    let f = app.library.get_file(&file_id).unwrap().unwrap();
    assert_eq!(f.thumb_count, pictures as i64);
    let report = app.scrub.report();
    let taken = report.get("playback_capture").unwrap();
    assert_eq!(taken.n("finished"), 1.0, "{}", report.to_json());
    // The worker finds this strip made and leaves it be (it makes the other files' own).
    make_missing(&app, &|| false);
    assert_eq!(std::fs::read(&strip).unwrap(), bin);
    assert!(!s.state.join(format!("v2/thumbs/{file_id}.part")).exists());
    drop(s.lib);
}

/// Scrubbing a cloud film warms its cache where the drag settles: once, at the bytes the
/// film's index says a landing there reads, and not while the drag moves or after a seek
/// has taken over. A thumbnail drag's hints never move the stream or what was watched.
#[test]
fn a_settled_scrub_warms_the_cache_where_it_rests() {
    use server::playing::landing::AHEAD_SETTLE;
    use shared::Us;
    let s = setup(true, |_| {});
    let app = s.core.app().clone();
    let cloud = cloud_film(&s).s("id").to_string();
    let mut d = ProtocolDemuxer::open(&s.core.url(&cloud), opts(KEY)).unwrap();
    let hint = d.scrub_hints().expect("the server takes scrub hints");
    let diag = || app.journal.plays.to_json().to_json();
    let warmed = || diag().matches("scrub_ahead").count();
    // A drag over thumbnails, a hint every 50 ms: nothing fetched while it moves.
    for t in [2, 4, 6, 8] {
        hint(Us::from_secs(t));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(warmed(), 0, "fetched mid-drag");
    wait_until("the drag settled", 5, || warmed() == 1);
    // The keyframe at or before 8 s (keyframes every 2 s from 0.005 s), from its cluster.
    let text = diag();
    assert!(text.contains("to_ms=8000 kf_ms=6005 range="), "{text}");
    std::thread::sleep(AHEAD_SETTLE * 2);
    assert_eq!(warmed(), 1);
    // Nothing was streamed or watched for it.
    assert_eq!(s.core.stats().seeks, 0);
    assert_eq!(s.core.stats().packets_out, 0);
    // A hint the player then seeks past is called off: the seek reads those bytes itself.
    hint(Us::from_secs(3));
    d.seek(Us::from_secs(1)).unwrap();
    d.read().unwrap();
    std::thread::sleep(AHEAD_SETTLE * 3);
    assert_eq!(warmed(), 1);
}

#[test]
fn the_player_can_ask_which_copies_a_film_has() {
    let s = setup(false, |_| {});
    let item = cloud_film(&s);
    let ask = |id: &str| get(s.api(), &format!("/api/v1/copies/{id}"), Some(KEY)).json();
    let copies = ask(item.s("id"));
    let copies = copies.get("copies").unwrap().arr();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].s("id"), item.s("id"));
    assert_eq!(copies[0].get("asked").and_then(Value::bool), Some(true));
    assert!(ask("nothing").get("copies").unwrap().arr().is_empty());
}
