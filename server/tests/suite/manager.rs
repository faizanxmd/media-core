//! The web manager's release tools, past what the book of doors (`doors.rs`) shows: what is
//! kept over a restart, what the AI is sent, what probing leaves behind in TorBox, and
//! removing one server copy safely.

use crate::common;
use crate::util::pretend::*;
use crate::util::*;
use server::json::Value;
use server::Config;
use std::net::SocketAddr;
use std::sync::Arc;

const ADMIN: &str = "mc_made-up-admin-key-0012";

struct Setup {
    lib: Library,
    core: server::Handle,
    http: server::doors::http::HttpHandle,
    ai: Fake,
    _fakes: Vec<Fake>,
}

fn setup_with(torbox_answer: Arc<Answer>) -> Setup {
    let tm = Fake::start(Arc::new(tmdb));
    let ti = Fake::start(Arc::new(torrentio));
    let tb = Fake::start(torbox_answer);
    let ai = Fake::start(Arc::new(deepseek));
    let lib = Library::new();
    lib.add("clip.mkv", "Movies/Arrival (2016)/Arrival (2016).mkv");
    lib.add("clip.mkv", "Movies/Sicario (2015)/Sicario (2015).mkv");
    touch(
        &lib.root,
        "Movies/Arrival (2016)/Arrival (2016).en.srt",
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    );
    let state = lib.dir.join("state");
    pair_devices(&state, &[("d_admin", "Laptop", "web", "admin", ADMIN)]);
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
    setup_with(Arc::new(torbox))
}

fn find(a: SocketAddr, body: &str) -> Value {
    let r = post_json(a, "/api/releases/find", Some(ADMIN), body);
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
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

/// Never what is in the library, a key or a file name.
#[test]
fn the_ai_hears_only_what_was_typed_and_nothing_once_it_is_off() {
    let s = setup();
    let a = s.http.addr();
    let ask = || {
        let text = r#"{"text":"Prefer IMAX and require English audio"}"#;
        post_json(a, "/api/releases/interpret", Some(ADMIN), text)
    };
    let search = |q: &str| {
        get(
            a,
            &format!("/api/tmdb/search?kind=smart&q={q}"),
            Some(ADMIN),
        )
    };
    assert_eq!((ask().status, search("arivl").status), (200, 200));
    // The same search again isn't sent again.
    search("ARIVL");
    let sent = s.ai.seen();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].contains("Prefer IMAX and require English audio") && sent[1].contains("arivl"));
    for private in ["Sicario", "made-up-torbox-key", "made-up-tmdb-key", ".mkv"] {
        assert!(!sent.concat().contains(private), "{private} was sent");
    }

    post_json(a, "/api/releases/prefs", Some(ADMIN), r#"{"ai":false}"#);
    ask();
    search("another");
    assert_eq!(s.ai.seen().len(), 2);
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
fn probing_reads_the_few_best_instant_releases_once_and_removes_what_it_added() {
    let clip = std::fs::read(data("clip.mkv")).unwrap();
    let clip = common::serve(Arc::new(clip), common::Mood::KeepAlive);
    let cdn = clip.url.clone();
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
