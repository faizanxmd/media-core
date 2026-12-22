//! Every door, knocked on by a stranger, a TV and an admin, in a made-up home: what each is
//! told is written down in `tests/data/doors.txt`, and must stay so. The apps people have
//! installed rely on it.
//!
//! After a change that is meant: `DOORS_RECORD=1 cargo test -p server --test integration
//! doors::`, then read what changed in that file. TorBox, TMDB, the release index and the AI
//! are stand-ins on loopback; nothing leaves the machine.

use crate::common;
use crate::manager::{self, Fake, H_1080, H_FRENCH, H_IMAX};
use crate::util::*;
use server::doors::entrance::{handle, DOORS};
use server::doors::http::{HttpHandle, Request};
use server::hash::{hex, sha256};
use server::json::{self, Value};
use server::library::catalog::path_id;
use server::Handle;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TV: &str = "mc_made-up-doors-tv-0021";
const ADMIN: &str = "mc_made-up-doors-admin-0022";
const EP1: &str = "TV Shows/A Show/Season 01/A Show - S01E01.mkv";
const EP2: &str = "TV Shows/A Show/Season 01/A Show - S01E02.mkv";
const HASH_A: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH_B: &str = "89abcdef0123456789abcdef0123456789abcdef";
/// TorBox skips videos under 50 MiB as samples.
const CLOUD_SIZE: u64 = 64 << 20;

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

/// A TorBox account with two films in it, which takes a third and gives up what it is told to.
fn torbox(cdn: String) -> Arc<manager::Answer> {
    let has = Mutex::new(vec![
        (7, HASH_A, "Made.Up.Film.2021.2160p.WEB-DL"),
        (8, HASH_B, "A.Film.2024.1080p.WEB-DL"),
    ]);
    Arc::new(move |_, path, body| {
        let mut has = has.lock().unwrap();
        let one = |&(id, hash, name): &(u64, &str, &str)| {
            format!(
                r#"{{"id":{id},"name":"{name}","hash":"{hash}","size":{CLOUD_SIZE},"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":3,"name":"{name}/{name}.mkv","short_name":"{name}.mkv","size":{CLOUD_SIZE}}}]}}"#
            )
        };
        let data = match path.strip_prefix("/v1/api/torrents/")? {
            p if p.starts_with("requestdl") => format!(r#""{cdn}""#),
            p if p.starts_with("checkcached") => {
                format!(r#"[{{"hash":"{H_IMAX}"}},{{"hash":"{H_1080}"}},{{"hash":"{H_FRENCH}"}}]"#)
            }
            p if p.starts_with("createtorrent") => {
                let hash = if body.contains(H_IMAX) {
                    H_IMAX
                } else {
                    H_1080
                };
                let id = if hash == H_IMAX { 9 } else { 10 };
                if !has.iter().any(|t| t.0 == id) {
                    has.push((id, hash, "Arrival.2016.IMAX.2160p.WEB-DL"));
                }
                format!(r#"{{"torrent_id":{id},"hash":"{hash}"}}"#)
            }
            p if p.starts_with("controltorrent") => {
                has.retain(|t| !body.contains(&format!(r#""torrent_id":{}"#, t.0)));
                "null".into()
            }
            p if p.starts_with("mylist?id=") => {
                let id = p["mylist?id=".len()..].split('&').next()?;
                one(has.iter().find(|t| t.0.to_string() == id)?)
            }
            p if p.starts_with("mylist") => {
                let all: Vec<_> = has.iter().map(one).collect();
                format!("[{}]", all.join(","))
            }
            _ => return None,
        };
        Some(format!(r#"{{"success":true,"data":{data}}}"#))
    })
}

struct Home {
    lib: Library,
    core: Handle,
    http: HttpHandle,
    _cdn: common::Server,
    _others: Vec<Fake>,
}

fn home() -> Home {
    let cdn = common::serve(
        Arc::new(Padded(std::fs::read(data("clip.mkv")).unwrap())),
        common::Mood::KeepAlive,
    );
    let others = vec![
        Fake::start(torbox(cdn.url.clone())),
        Fake::start(Arc::new(manager::tmdb)),
        Fake::start(Arc::new(manager::torrentio)),
        Fake::start(Arc::new(manager::deepseek)),
        Fake::start(Arc::new(|_, _, _| Some(r#"{"tag_name":"v99.0.0"}"#.into()))),
    ];
    let lib = Library::new();
    let mut day = Duration::from_secs(1_700_000_000);
    for (clip, to) in [
        ("clip.mkv", FILM),
        ("clip.mkv", "Movies/Arrival (2016)/Arrival (2016).mkv"),
        ("clip.mkv", "Movies/Sicario (2015)/Sicario (2015).mkv"),
        ("clip.mkv", EP1),
        ("clip.mp4", EP2),
    ] {
        lib.add(clip, to);
        // Added long ago and a day apart, so "recently added" has one right order.
        day += Duration::from_secs(86_400);
        let file = std::fs::File::options()
            .append(true)
            .open(lib.root.join(to))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + day).unwrap();
    }
    touch(
        &lib.root,
        "Movies/A Film (2024)/A Film (2024).en.srt",
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    );
    let state = lib.dir.join("state");
    touch(&state, "tmdb/img/w500_abcdef.jpg", b"\xff\xd8jpeg");
    touch(&state, "app/media-core.json", br#"{"version":"1.2.3"}"#);
    touch(&state, "app/media-core.apk", b"made-up app");
    let device = |id: &str, name: &str, kind: &str, role: &str, key: &str| {
        let hash = server::doors::auth::hash_token(key);
        format!(
            r#"{{"id":"{id}","name":"{name}","kind":"{kind}","role":"{role}","hash":"{hash}","created":1,"seen":1}}"#
        )
    };
    let devices = [
        device("d_tv", "Living room TV", "tv", "player", TV),
        device("d_admin", "Laptop", "web", "admin", ADMIN),
        device("d_old", "Old phone", "phone", "player", "mc_made-up-old"),
    ];
    touch(
        &state,
        "devices.json",
        format!(r#"{{"v":1,"devices":[{}]}}"#, devices.join(",")).as_bytes(),
    );
    let at = |i: usize| format!("http://{}", others[i].addr);
    let core = lib.serve_with(|c| {
        c.name = "Test Library".into();
        c.state = Some(state);
        c.torbox_key = Some("made-up-torbox-key".into());
        c.torbox_api_base = Some(at(0));
        c.tmdb_key = Some("made-up-tmdb-key".into());
        c.tmdb_api_base = Some(format!("{}/3", at(1)));
        c.tmdb_img_base = Some(format!("{}/img", at(1)));
        c.torrentio_base = Some(at(2));
        c.deepseek_key = Some("made-up-deepseek-key".into());
        c.deepseek_url = Some(format!("{}/chat", at(3)));
        c.releases_url = Some(at(4));
    });
    let http = serve_http(&core);
    Home {
        lib,
        core,
        http,
        _cdn: cdn,
        _others: others,
    }
}

/// Numbers that differ from one run, or one computer, to the next.
const VARY: &[&str] = &[
    "uptime",
    "machine",
    "created",
    "seen",
    "added",
    "at",
    "since",
    "secs",
    "updated",
    "ts",
    "cached_films",
    "connections",
    "bytes_out",
    "core_port",
    "disk_usage",
    "max_bytes",
    "min_free_bytes",
    "punch_hole_supported",
    "session_id",
    "installed",
    "version",
    "time",
    "started",
    "lan",
    "expires",
    "mac",
    "last_played",
    "updated_at",
    "created_at",
    "disk_ok",
    "engine_version",
    "engine_build",
    "now",
    "day",
    "first_seen",
    "freed_bytes",
    "evicted",
    "media_bytes",
    "mtime",
    "last_seen",
    "aria2_ok",
    "finished",
    "ended_at",
    "modified",
    "added_at",
    "opened_unix_ms",
    "began_unix_ms",
    "began_s_ago",
    "heard_s_ago",
    "age_s",
    "opened_s_ago",
    "open_ms",
    "cache_coverage",
];

/// `s` with every `<mark><at least n letters or digits of an id>` told as `<mark>~`.
fn hide(s: &str, mark: &str, n: usize) -> String {
    let mut out = String::new();
    let mut s = s;
    while let Some(i) = s.find(mark) {
        let (a, b) = s.split_at(i + mark.len());
        let rest = b.trim_start_matches(|c: char| c.is_ascii_hexdigit());
        out.push_str(a);
        if b.len() - rest.len() >= n {
            out.push('~');
            s = rest;
        } else {
            s = b;
        }
    }
    out + s
}

struct Book {
    home: Home,
    text: String,
    /// What is made up afresh each run, and the name it gets in the book.
    names: Vec<(String, String)>,
    knocked: BTreeSet<(String, String)>,
}

impl Book {
    fn addr(&self) -> SocketAddr {
        self.home.http.addr()
    }

    fn named(&mut self, what: &str, name: &str) {
        if !what.is_empty() && !self.names.iter().any(|(w, _)| w == what) {
            self.names.push((what.into(), format!("<{name}>")));
        }
    }

    fn tidy(&self, v: &mut Value) {
        match v {
            Value::Obj(fields) => {
                for (k, v) in fields {
                    match v {
                        Value::Null => {}
                        v if VARY.contains(&k.as_str()) => *v = "~".into(),
                        v => self.tidy(v),
                    }
                }
            }
            Value::Arr(items) => items.iter_mut().for_each(|v| self.tidy(v)),
            _ => {}
        }
    }

    fn plain(&self, s: &str) -> String {
        let mut s = s.to_string();
        for (what, name) in &self.names {
            s = s.replace(what, name);
        }
        // Ports on loopback, new devices, new profiles, and how many lookups were in flight.
        for (mark, n) in [
            ("127.0.0.1:", 2),
            ("\"d_", 12),
            ("\"p-", 32),
            ("TMDB didn't answer ", 1),
        ] {
            s = hide(&s, mark, n);
        }
        s
    }

    fn told(&self, r: &Resp) -> String {
        let mut out = r.status.to_string();
        let body = match json::parse(r.text().trim()) {
            Ok(mut v) => {
                self.tidy(&mut v);
                v.to_json()
            }
            Err(_) if r.body.len() < 300 && r.body.is_ascii() => format!("{:?}", r.text()),
            Err(_) if r.body.starts_with(b"<!doctype html") => "the web page".into(),
            Err(_) => format!("{} bytes, {}", r.body.len(), &hex(&sha256(&r.body))[..12]),
        };
        for (k, v) in &r.headers {
            let plain = k == "Content-Type" && v.starts_with("application/json");
            if !plain && k != "Content-Length" && k != "Connection" {
                let _ = write!(out, " [{k}: {v}]");
            }
        }
        self.plain(&format!("{out} {body}"))
    }

    fn ask(
        &self,
        key: Option<&str>,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: &str,
    ) -> Resp {
        let bearer = key.map(|k| format!("Bearer {k}"));
        let mut h: Vec<(&str, &str)> = extra.to_vec();
        if let Some(b) = &bearer {
            h.push(("Authorization", b));
        }
        if method == "POST" && !extra.iter().any(|(k, _)| *k == "Content-Type") {
            h.push(("Content-Type", "application/json"));
        }
        request(self.addr(), method, path, &h, body.as_bytes())
    }

    /// Everyone knocks: the stranger, the TV, then the admin, whose answer is given back.
    fn knock_with(&mut self, method: &str, path: &str, extra: &[(&str, &str)], body: &str) -> Resp {
        let long = format!("({} bytes)", body.len());
        let body_shown = if body.len() > 999 { &long } else { body };
        let shown = self.plain(&format!("{method} {path} {body_shown}"));
        let _ = write!(self.text, "\n{}", shown.trim_end());
        for (k, v) in extra {
            let _ = write!(self.text, " [{k}: {v}]");
        }
        self.text.push('\n');
        let mut before = String::new();
        let mut last = None;
        for (who, key) in [("stranger", None), ("tv", Some(TV)), ("admin", Some(ADMIN))] {
            let r = self.ask(key, method, path, extra, body);
            let told = self.told(&r);
            let same = if told == before { "the same" } else { &told };
            let _ = writeln!(self.text, "  {who}: {same}");
            before = told;
            last = Some(r);
        }
        self.knocked
            .insert((method.into(), path.split('?').next().unwrap().into()));
        last.unwrap()
    }

    fn get(&mut self, path: &str) -> Resp {
        self.knock_with("GET", path, &[], "")
    }

    fn post(&mut self, path: &str, body: &str) -> Resp {
        self.knock_with("POST", path, &[], body)
    }

    fn title(&mut self, s: &str) {
        let _ = write!(self.text, "\n== {s}\n");
    }
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "waited for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn fits(pattern: &str, path: &str) -> bool {
    let (a, b): (Vec<_>, Vec<_>) = (pattern.split('/').collect(), path.split('/').collect());
    a.len() == b.len() && a.iter().zip(&b).all(|(p, s)| p.starts_with('{') || p == s)
}

/// Settles the home and gives everything in it that is made up afresh a name.
fn settle(b: &mut Book) -> (String, String) {
    let app = b.home.core.app().clone();
    app.refresh(true);
    app.sync_tmdb();
    app.sync_library();
    app.sync_torbox_library();
    let a = b.addr();
    let cloud = || {
        let l = get(a, "/api/v1/movies", Some(TV)).json();
        let found = l
            .get("items")
            .unwrap()
            .arr()
            .iter()
            .find(|v| v.s("source") == "torbox");
        found.cloned()
    };
    wait("the TorBox films to be read", || {
        app.sync_torbox_library();
        let copies = format!("/api/v1/copies/{}", path_id(FILM));
        let copies = get(a, &copies, Some(TV)).json();
        let read = |v: &Value| v.get("info").is_some();
        cloud().as_ref().is_some_and(read)
            && matches!(copies.get("copies").unwrap().arr(), l if l.len() == 2 && l.iter().all(read))
    });
    let dir = b.home.lib.dir.to_string_lossy().into_owned();
    b.named(&dir, "home");
    let all = get(a, "/api/v2/library", Some(ADMIN)).json();
    let mut titles = all.get("titles").unwrap().arr().to_vec();
    titles.sort_by_key(|t| (t.s("title").to_string(), t.to_json().len()));
    name_titles(b, &titles);
    (cloud().unwrap().s("id").to_string(), b.names[0].0.clone())
}

/// Names every title, edition and file of `v` after its film.
fn name_titles(b: &mut Book, list: &[Value]) {
    fn walk(b: &mut Book, v: &Value, of: &str) {
        match v {
            Value::Obj(fields) => {
                let of = match v.s("title") {
                    "" => of.to_string(),
                    t => t.to_lowercase().replace(' ', "-"),
                };
                for (k, x) in fields {
                    let is_id = k == "id" || k.ends_with("_id");
                    match x.str() {
                        Some(s) if is_id && s.len() > 8 => {
                            let n = b.names.iter().filter(|(_, m)| m.contains(&of)).count();
                            b.named(s, &format!("{of}-{n}"));
                        }
                        _ => walk(b, x, &of),
                    }
                }
            }
            Value::Arr(items) => items.iter().for_each(|x| walk(b, x, of)),
            _ => {}
        }
    }
    for t in list {
        walk(b, t, "");
    }
}

fn walk_the_house() -> Book {
    let mut b = Book {
        home: home(),
        text: String::from("What every door says. Made by server/tests/suite/doors.rs; `~` is what differs each time.\n"),
        names: Vec::new(),
        knocked: BTreeSet::new(),
    };
    let (cloud, _) = settle(&mut b);
    let film = path_id(FILM);
    let (ep1, ep2) = (path_id(EP1), path_id(EP2));
    let show = path_id("TV Shows/A Show");

    b.title("Finding the server and coming in");
    for p in [
        "/",
        "/index.html",
        "/api/v1/hello",
        "/api/v1/prove",
        "/api/v1/prove?k=nobody&n=0011",
        "/api/v1/app",
        "/api/v1/app.apk",
        "/api/v1/phone-app",
        "/api/v1/phone-app.apk",
        "/api/setup/state",
        "/api/v1/me",
        "/api/v1/speedtest",
    ] {
        b.get(p);
    }
    b.post("/api/setup/claim", r#"{"code":"AAAA-AAAA","name":"Me"}"#);
    pairing(&mut b);

    b.title("Watching");
    for p in [
        "home",
        "movies",
        "shows",
        "search?q=film",
        "search?q=nothing+here",
    ] {
        b.get(&format!("/api/v1/{p}"));
    }
    for id in [&film, &ep1, &show, &cloud, &"nobody".to_string()] {
        b.get(&format!("/api/v1/item/{id}"));
        b.get(&format!("/api/v1/copies/{id}"));
        b.get(&format!("/api/v1/thumbs/{id}?v=2"));
        b.get(&format!("/api/v1/sub/{id}/0"));
        let start = [("Range", "bytes=0-99")];
        b.knock_with("GET", &format!("/api/v1/stream/{id}"), &start, "");
        b.knock_with(
            "GET",
            &format!("/api/v1/stream/{id}/name.mkv?dl=1"),
            &start,
            "",
        );
        b.knock_with("HEAD", &format!("/api/v1/stream/{id}"), &[], "");
    }
    for p in [
        "w500/abcdef.jpg",
        "w500/nobody.jpg",
        "w1/abcdef.jpg",
        "w500/..jpg",
    ] {
        b.get(&format!("/api/v1/img/{p}"));
    }
    for id in [&film, &ep1, &cloud, &"nobody".to_string()] {
        b.post(
            "/api/v1/progress",
            &format!(r#"{{"id":"{id}","pos":4000,"dur":12000,"at":1}}"#),
        );
        b.post(
            "/api/v1/watched",
            &format!(r#"{{"id":"{id}","watched":true}}"#),
        );
        b.post(
            "/api/v1/watched",
            &format!(r#"{{"id":"{id}","watched":false}}"#),
        );
    }
    b.post("/api/v1/progress", r#"{"id":"x","seq":0,"session":"s"}"#);
    let nobody = [("X-Media-Core-Profile", "nobody")];
    let about = format!(r#"{{"id":"{ep2}","pos":1,"watched":true}}"#);
    for p in ["progress", "watched"] {
        b.knock_with("POST", &format!("/api/v1/{p}"), &nobody, &about);
    }
    b.post(
        "/api/v1/diag",
        r#"{"attempt":"a-made-up-attempt","state":"playing","path":"x"}"#,
    );
    b.post(
        "/api/v1/diag",
        r#"{"attempt":"a-made-up-attempt","path":"x","report":{"outcome":"closed","age_ms":9000,"first_frame_ms":900}}"#,
    );
    b.post("/api/v1/diag", "{}");
    b.post(
        "/api/v1/diag",
        &format!(r#"{{"x":"{}"}}"#, "y".repeat(64 << 10)),
    );

    b.title("Who watches");
    b.get("/api/v1/profiles");
    let made = b
        .post("/api/profiles", r#"{"name":"Guest"}"#)
        .json()
        .s("id")
        .to_string();
    b.named(&made, "guest");
    b.post("/api/profiles", r#"{"name":""}"#);
    for id in [&made, &"nobody".to_string(), &"default".to_string()] {
        b.post(
            &format!("/api/profiles/{id}/rename"),
            r#"{"name":"Visitor"}"#,
        );
        b.post(&format!("/api/profiles/{id}/delete"), "{}");
    }

    b.title("Looking after the library");
    library(&mut b, &film);

    b.title("TorBox and finding releases");
    releases(&mut b);

    b.title("How it is going");
    for p in [
        "/api/playing",
        "/api/events",
        "/api/system",
        "/api/tools",
        "/api/v2/cache",
        "/api/v2/diag",
        "/api/v2/telemetry",
        "/api/v2/telemetry/attempts?days=7",
        "/api/v2/telemetry/viewing",
        "/api/v2/telemetry/viewing?profile=default",
    ] {
        b.get(p);
    }
    b.post("/api/events/clear", "{}");
    for body in [
        r#"{"profile":"nobody"}"#,
        r#"{"profile":"default","viewing":true}"#,
        r#"{"diagnostics":false}"#,
    ] {
        b.post("/api/v2/telemetry/settings", body);
    }
    for what in ["", "viewing", "diagnostics", "all"] {
        b.post(
            "/api/v2/telemetry/delete",
            &format!(r#"{{"what":"{what}"}}"#),
        );
    }

    b.title("Taking things away");
    away(&mut b, &film);
    manners(&mut b, &film);
    b
}

fn pairing(b: &mut Book) {
    let asks = r#"{"kind":"phone","name":"New phone"}"#;
    b.post("/api/v1/pair/poll", r#"{"poll":"nobody"}"#);
    b.get("/api/pair/ABCDEF");
    for p in ["approve", "deny"] {
        b.post(
            &format!("/api/pair/{p}"),
            r#"{"code":"ABCDEF","name":"","role":""}"#,
        );
    }
    for (kind, then) in [("phone", "approve"), ("web", "approve"), ("tv", "deny")] {
        let body = asks.replace("phone\"", &format!("{kind}\""));
        let r = post_json(b.addr(), "/api/v1/pair/start", None, &body);
        let v = r.json();
        for k in ["code", "poll", "url"] {
            b.named(v.s(k), &format!("{kind}-{k}"));
        }
        let (code, poll) = (v.s("code").to_string(), v.s("poll").to_string());
        b.named(&code.replace('-', ""), &format!("{kind}-code"));
        let told = b.told(&r);
        let _ = write!(
            b.text,
            "\nPOST /api/v1/pair/start {body}\n  stranger: {told}\n"
        );
        b.knocked
            .insert(("POST".into(), "/api/v1/pair/start".into()));
        let body = format!(r#"{{"poll":"{poll}"}}"#);
        b.post("/api/v1/pair/poll", &body);
        b.get(&format!("/api/pair/{code}"));
        b.get("/api/devices");
        b.post(
            &format!("/api/pair/{then}"),
            &format!(r#"{{"code":"{code}","name":"Named","role":"player"}}"#),
        );
        let r = post_json(b.addr(), "/api/v1/pair/poll", None, &body);
        if let Some(t) = r.json().get("token").and_then(Value::str) {
            b.named(t, "a new key");
        }
        if let Some(c) = r.header("Set-Cookie") {
            let t = c
                .trim_start_matches("mc_session=")
                .split(';')
                .next()
                .unwrap();
            b.named(t, "a new key");
        }
        let told = b.told(&r);
        let _ = write!(b.text, "\nand the new device hears\n  {told}\n");
    }
    let list = get(b.addr(), "/api/devices", Some(ADMIN)).json();
    for d in list.get("devices").unwrap().arr() {
        if d.s("name") == "Named" {
            b.named(d.s("id"), &format!("the-new-{}", d.s("kind")));
        }
    }
    b.get("/api/devices");
    b.post("/api/devices/d_old/revoke", "{}");
    b.post("/api/devices/nobody/revoke", "{}");
}

/// The file and edition ids of the title called `name`.
fn copies(b: &Book, name: &str) -> (String, Vec<(String, String)>) {
    let all = get(b.addr(), "/api/v2/library", Some(ADMIN)).json();
    let t = all
        .get("titles")
        .unwrap()
        .arr()
        .iter()
        .find(|t| t.s("title") == name)
        .unwrap();
    let id = t.s("id").to_string();
    let page = get(b.addr(), &format!("/api/v2/title/{id}"), Some(ADMIN)).json();
    let mut out = Vec::new();
    for e in page.get("title").unwrap().get("editions").unwrap().arr() {
        for f in e.get("files").unwrap().arr() {
            out.push((e.s("id").to_string(), f.s("id").to_string()));
        }
    }
    (id, out)
}

fn library(b: &mut Book, film: &str) {
    b.get("/api/library");
    b.get("/api/v2/library");
    let (id, has) = copies(b, "A Film");
    b.get(&format!("/api/v2/title/{id}"));
    b.get("/api/v2/title/nobody");
    b.post("/api/library/rescan", "{}");
    b.post("/api/tmdb/sync", "{}");
    for q in [
        "",
        "?q=Arrival",
        "?q=Dark&kind=show",
        "?q=Arrival&kind=multi",
        "?q=arivl&kind=smart",
        "?id=nobody",
        &format!("?id={film}"),
    ] {
        b.get(&format!("/api/tmdb/search{q}"));
    }
    for q in ["", "?tmdb=329865", "?tmdb=70523&kind=show", "?tmdb=5"] {
        b.get(&format!("/api/tmdb/details{q}"));
    }
    for (id, tmdb) in [(film, 329865), (film, 5), ("nobody", 1), (&path_id(EP1), 1)] {
        b.post(
            "/api/library/match",
            &format!(r#"{{"id":"{id}","tmdb":{tmdb}}}"#),
        );
    }
    b.post(
        "/api/library/match",
        &format!(r#"{{"id":"{film}","tmdb":0}}"#),
    );
    b.post("/api/v2/editions/split", "{}");
    let split = b.post("/api/v2/editions/split", r#"{"file_id":"nobody"}"#);
    assert!(split.status >= 400);
    b.post("/api/v2/editions/merge", r#"{"keep_edition_id":"x"}"#);
    b.post(
        "/api/v2/editions/merge",
        r#"{"keep_edition_id":"x","absorb_edition_id":"y"}"#,
    );
    let (edition, file) = has[0].clone();
    for (t, e) in [
        (id.as_str(), edition.as_str()),
        ("another", &edition),
        (&id, "nobody"),
        ("", ""),
    ] {
        b.post(
            "/api/v2/editions/default",
            &format!(r#"{{"title_id":"{t}","edition_id":"{e}"}}"#),
        );
    }
    for body in [
        "{}",
        r#"{"confirm":true}"#,
        r#"{"confirm":true,"file_id":"nobody"}"#,
    ] {
        b.post("/api/v2/cache/evict", body);
    }
    b.post(
        "/api/v2/cache/evict",
        &format!(r#"{{"confirm":true,"file_id":"{file}"}}"#),
    );
}

fn releases(b: &mut Book) {
    b.get("/api/torbox");
    for q in [
        "",
        "?imdb=tt2543164",
        "?tmdb=329865",
        "?tmdb=5",
        "?imdb=tt0000001",
    ] {
        b.get(&format!("/api/torbox/discover{q}"));
    }
    for body in [
        "{}",
        r#"{"magnet":"magnet:?xt=urn:btih:3333333333333333333333333333333333333333"}"#,
    ] {
        b.post("/api/torbox/add", body);
    }
    b.get("/api/releases/prefs");
    b.get("/api/releases/prefs?key=movie:329865");
    for body in [
        "{}",
        r#"{"key":"bad key"}"#,
        r#"{"defaults":{"language":{"value":"klingon"}}}"#,
        r#"{"key":"movie:329865","title":{"language":{"value":"english","required":true}}}"#,
        r#"{"key":"movie:329865","title":null}"#,
        r#"{"ai":false}"#,
    ] {
        b.post("/api/releases/prefs", body);
    }
    let find = [
        "{}",
        r#"{"kind":"movie","tmdb":329865,"probe":false}"#,
        r#"{"kind":"movie","tmdb":329865,"probe":false,"prefs":{"language":{"value":"french","required":true}}}"#,
        r#"{"kind":"movie","tmdb":329865,"probe":false,"prefs":{"language":{"value":"klingon"}}}"#,
        r#"{"kind":"movie","imdb":"tt0000001","probe":false}"#,
    ];
    for body in find {
        b.post("/api/releases/find", body);
    }
    let read = r#"{"text":"english only, the biggest picture"}"#;
    b.post("/api/releases/interpret", read);
    b.post("/api/releases/prefs", r#"{"ai":true}"#);
    b.post("/api/releases/interpret", read);
    b.post("/api/releases/find", find[1]);
    for body in [
        "{}".to_string(),
        format!(
            r#"{{"hash":"{H_IMAX}","mode":"stream","tmdb":329865,"title":"Arrival","year":2016,"kind":"movie"}}"#
        ),
    ] {
        let r = b.post("/api/torbox/grab", &body);
        if r.status == 200 {
            assert!(!r.json().s("title_id").is_empty());
        }
    }
    b.post("/api/torbox/download", r#"{"file_id":3}"#);
    b.post("/api/torbox/delete", "{}");
    b.post("/api/torbox/delete", r#"{"torrent_id":9}"#);
    b.post("/api/torbox/delete", r#"{"torrent_id":7}"#);
    b.get("/api/torbox");
}

fn away(b: &mut Book, film: &str) {
    b.get("/api/jobs");
    b.post("/api/jobs", "{}");
    b.post("/api/jobs/nobody/cancel", "{}");
    b.post("/api/jobs/nobody/retry", "{}");
    b.post("/api/clear", "{}");
    b.post("/api/probe", r#"{"url":"file:///etc/hosts"}"#);
    b.post("/api/v2/titles/forget", "{}");
    b.post("/api/v2/titles/forget", r#"{"title_id":"nobody"}"#);
    b.post("/api/v2/files/remove-local", r#"{"file_id":"nobody"}"#);
    let (id, has) = copies(b, "Sicario");
    for last in ["", r#","last":true"#, ""] {
        let body = format!(r#"{{"file_id":"{}"{last}}}"#, has[0].1);
        b.post("/api/v2/files/remove-local", &body);
    }
    b.post(
        "/api/v2/titles/forget",
        &format!(r#"{{"title_id":"{id}"}}"#),
    );
    b.post("/api/library/delete", r#"{"id":"nobody"}"#);
    b.post("/api/library/delete", &format!(r#"{{"id":"{film}"}}"#));
    assert!(!b.home.lib.root.join(FILM).exists());
    b.get("/api/v1/movies");
}

/// The rules at the entrance, the same for every door.
fn manners(b: &mut Book, film: &str) {
    b.title("The rules at the entrance");
    b.get("/api/v1/nothing");
    b.get("/nothing");
    b.get("//api/v1/hello");
    b.get("/api/v1/hello/");
    b.get("/api/system/");
    for (k, v) in [
        ("Host", "films.example.com"),
        ("Host", "media.local"),
        ("Cookie", "mc_session=mc_made-up-doors-admin-0022"),
    ] {
        b.knock_with("GET", "/api/v1/me", &[(k, v)], "");
    }
    for h in [
        ("Sec-Fetch-Site", "cross-site"),
        ("Content-Type", "text/plain"),
        ("Content-Type", "application/json; charset=utf-8"),
    ] {
        b.knock_with("POST", "/api/events/clear", &[h], "{}");
    }
    let doors: Vec<(String, String)> = DOORS
        .iter()
        .map(|d| (d.method.to_string(), filled(d.address, film)))
        .collect();
    // Not JSON, and the wrong way of asking.
    for (method, path) in &doors {
        if method == "POST" {
            b.knock_with("POST", path, &[], "{not json");
        }
        let wrong = if method == "POST" { "GET" } else { "POST" };
        b.knock_with(wrong, path, &[], if wrong == "POST" { "{}" } else { "" });
        b.knock_with("DELETE", path, &[], "");
    }
    // From the internet, and over Tailscale.
    let local = b.addr();
    for (from, peer) in [("the internet", "203.0.113.9"), ("Tailscale", "100.64.0.7")] {
        let _ = write!(b.text, "\nEvery door, from {from}\n");
        for (method, path) in &doors {
            let req = Request {
                method: method.clone(),
                path: path.clone(),
                query: vec![],
                headers: vec![("content-type".into(), "application/json".into())],
                body: b"{}".to_vec(),
                peer: peer.parse().unwrap(),
            };
            let r = handle(&b.home.core, local, &req);
            let shown = b.plain(path);
            let _ = writeln!(b.text, "  {method} {shown}: {}", r.status);
        }
    }
}

fn filled(pattern: &str, film: &str) -> String {
    [
        ("{id}", film),
        ("{n}", "0"),
        ("{size}", "w500"),
        ("{file}", "abcdef.jpg"),
        ("{name}", "name.mkv"),
        ("{code}", "ABCDEF"),
        ("{action}", "pause"),
    ]
    .iter()
    .fold(pattern.to_string(), |p, (a, b)| p.replace(a, b))
}

#[test]
fn every_door_says_what_it_always_said() {
    let book = walk_the_house();
    for d in DOORS {
        let here = |(m, p): &(String, String)| m == d.method && fits(d.address, p);
        let knocked = book.knocked.iter().any(here);
        assert!(knocked, "nobody knocked on {} {}", d.method, d.address);
    }
    let at = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/doors.txt");
    if std::env::var_os("DOORS_RECORD").is_some() {
        std::fs::write(&at, &book.text).unwrap();
        return;
    }
    let was = std::fs::read_to_string(&at).unwrap();
    let mut asked = "";
    for (i, (was, now)) in was.lines().zip(book.text.lines()).enumerate() {
        if !was.starts_with("  ") {
            asked = was;
        }
        assert_eq!(now, was, "line {} of doors.txt, after {asked:?}", i + 1);
    }
    assert_eq!(book.text.lines().count(), was.lines().count());
}
