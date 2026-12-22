//! Every door, knocked on from outside, in a made-up home.
//!
//! `tests/data/doors.txt` is the test: who asks for what, and what they must be told. This
//! file only reads it, asks, and compares. To add a case, write its line there. To write
//! down answers, new or changed on purpose, run
//! `DOORS_RECORD=1 cargo test -p server --test integration doors::` and read the diff: the
//! apps people have installed rely on these answers.
//!
//! In the book `~` stands for anything, and `<a-name>` for something made up afresh each
//! run: where a name first turns up in an answer, it is learnt; after that it must be the same.

use crate::common;
use crate::util::pretend::{self, Fake};
use crate::util::*;
use server::doors::entrance::{handle, May, DOORS};
use server::doors::http::{HttpHandle, Request};
use server::hash::{hex, sha256};
use server::json::{self, Value};
use server::library::catalog::path_id;
use server::Handle;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TV: &str = "mc_made-up-doors-tv-0021";
const ADMIN: &str = "mc_made-up-doors-admin-0022";
const HOUSEHOLD: &[(&str, &str, &str, &str, &str)] = &[
    ("d_tv", "Living room TV", "tv", "player", TV),
    ("d_admin", "Laptop", "web", "admin", ADMIN),
    ("d_old", "Old phone", "phone", "player", "mc_made-up-old"),
];
const ARRIVAL: &str = "Movies/Arrival (2016)/Arrival (2016).mkv";
const SICARIO: &str = "Movies/Sicario (2015)/Sicario (2015).mkv";
/// Only in TorBox.
const MADE_UP_FILM: &str = "cloud_e91b6abfb3a0";
const EP1: &str = "TV Shows/Dark/Season 01/Dark - S01E01.mkv";
const EP2: &str = "TV Shows/Dark/Season 01/Dark - S01E02.mkv";

/// The test clip, followed by nothing up to the size of a film.
struct Padded(Vec<u8>);

impl common::Body for Padded {
    fn len(&self) -> u64 {
        pretend::CLOUD_SIZE
    }
    fn fill(&self, offset: u64, buf: &mut [u8]) {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.0.get(offset as usize + i).copied().unwrap_or(0);
        }
    }
}

struct Home {
    lib: Library,
    http: HttpHandle,
    _core: Handle,
    _cdn: common::Server,
    _others: Vec<Fake>,
}

/// Three films and a show on the disk, two films in TorBox, and a TV and a laptop paired.
fn home() -> Home {
    let clip = Padded(std::fs::read(data("clip.mkv")).unwrap());
    let cdn = common::serve(Arc::new(clip), common::Mood::KeepAlive);
    let others = vec![
        Fake::start(pretend::torbox_account(cdn.url.clone())),
        Fake::start(Arc::new(pretend::tmdb)),
        Fake::start(Arc::new(pretend::torrentio)),
        Fake::start(Arc::new(pretend::deepseek)),
        Fake::start(Arc::new(|_, _, _| Some(r#"{"tag_name":"v99.0.0"}"#.into()))),
    ];
    let lib = Library::new();
    let mut day = Duration::from_secs(1_700_000_000);
    for to in [FILM, ARRIVAL, SICARIO, EP1, EP2] {
        lib.add(if to == EP2 { "clip.mp4" } else { "clip.mkv" }, to);
        // Added long ago and a day apart, so "recently added" has one right order.
        day += Duration::from_secs(86_400);
        let file = std::fs::File::options()
            .append(true)
            .open(lib.root.join(to))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + day).unwrap();
    }
    let subtitles = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";
    touch(&lib.root, &FILM.replace(".mkv", ".en.srt"), subtitles);
    let state = lib.dir.join("state");
    touch(&state, "tmdb/img/w500_abcdef.jpg", b"\xff\xd8jpeg");
    touch(&state, "app/media-core.json", br#"{"version":"1.2.3"}"#);
    touch(&state, "app/media-core.apk", b"made-up app");
    pair_devices(&state, HOUSEHOLD);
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
    let app = core.app();
    app.refresh(true);
    app.sync_library();
    // Until every copy has been read, the two in TorBox too.
    let t = Instant::now();
    let read = |id: &str| {
        let r = get(http.addr(), &format!("/api/v1/copies/{id}"), Some(TV));
        r.text().matches("\"info\"").count()
    };
    while read(&path_id(FILM)) != 2 || read(MADE_UP_FILM) != 1 {
        assert!(t.elapsed() < Duration::from_secs(20), "TorBox wasn't read");
        std::thread::sleep(Duration::from_millis(20));
        app.sync_torbox_library();
    }
    Home {
        lib,
        http,
        _core: core,
        _cdn: cdn,
        _others: others,
    }
}

/// Names, and what they stand for in this run.
struct Names(Vec<(String, String)>);

/// The first `<a-name>` in `s`: where it starts and ends.
fn name_in(s: &str) -> Option<(usize, usize)> {
    s.match_indices('<').find_map(|(i, _)| {
        let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        let end = i + 1 + s[i + 1..].find(|c| !word(c))?;
        (s[end..].starts_with('>') && end > i + 1).then_some((i, end + 1))
    })
}

impl Names {
    /// `s` with each known name replaced by what it stands for.
    fn real(&self, s: &str) -> String {
        let put = |s: String, (name, real): &(String, String)| s.replace(name, real);
        self.0.iter().fold(s.to_string(), put)
    }

    /// `s` with everything that has a name called by it.
    fn named(&self, s: &str) -> String {
        let put = |s: String, (name, real): &(String, String)| s.replace(real, name);
        self.0.iter().fold(s.to_string(), put)
    }

    /// Whether `now` is what the book says, learning the names it meets for the first time.
    fn fits(&mut self, book: &str, now: &str) -> bool {
        let book = self.real(book);
        let (mut left, mut now) = (book.as_str(), now);
        let mut learnt = Vec::new();
        let mut open: Option<&str> = None;
        loop {
            let tilde = left.find('~').map(|i| (i, i + 1));
            let next = name_in(left).into_iter().chain(tilde).min();
            let words = &left[..next.map_or(left.len(), |(i, _)| i)];
            let at = match (open, next) {
                (None, _) => now.starts_with(words).then_some(0),
                (_, None) => now.ends_with(words).then(|| now.len() - words.len()),
                _ => now.find(words),
            };
            let Some(at) = at else { return false };
            if let Some(name) = open.filter(|n| *n != "~") {
                learnt.push((name.to_string(), now[..at].to_string()));
            }
            now = &now[at + words.len()..];
            let Some((i, end)) = next else { break };
            open = Some(&left[i..end]);
            left = &left[end..];
        }
        let fits = now.is_empty() && learnt.iter().all(|(_, real)| !real.is_empty());
        if fits {
            self.0.extend(learnt);
        }
        fits
    }

    /// What to write down for `now`: the book's own words wherever they still fit.
    fn told(&mut self, book: Option<&Value>, now: Value) -> Value {
        match (book, now) {
            (Some(Value::Str(b)), Value::Str(n)) if self.fits(b, &n) => b.as_str().into(),
            (Some(Value::Str(b)), n) if b == "~" && n != Value::Null => "~".into(),
            (_, Value::Str(n)) => self.named(&n).into(),
            (b, Value::Arr(now)) => {
                let was = b.map_or(&[][..], Value::arr);
                let each = now.into_iter().enumerate();
                Value::Arr(each.map(|(i, v)| self.told(was.get(i), v)).collect())
            }
            (b, Value::Obj(now)) => {
                let each = now.into_iter().map(|(k, v)| {
                    let k = self.named(&k);
                    let told = self.told(b.and_then(|b| b.get(&k)), v);
                    (k, told)
                });
                Value::Obj(each.collect())
            }
            (_, now) => now,
        }
    }
}

/// JSON a person can read, in lines of a fair length.
fn lay_out(v: &Value, deep: usize) -> String {
    const WIDE: usize = 110;
    let flat = [("\\u003c", "<"), ("\\u003e", ">"), ("\\u0026", "&")]
        .iter()
        .fold(v.to_json(), |s, (from, to)| s.replace(from, to));
    if deep + flat.len() <= WIDE || v.arr().is_empty() && v.members().is_empty() {
        return flat;
    }
    let members = v.members().iter().map(|(k, v)| {
        let key = Value::from(k.as_str()).to_json();
        format!("{key}:{}", lay_out(v, deep + 2))
    });
    let parts: Vec<String> = members
        .chain(v.arr().iter().map(|v| lay_out(v, deep + 2)))
        .collect();
    let new_line = format!("\n{}", " ".repeat(deep + 2));
    let (mut out, mut room) = (flat[..1].to_string(), 0);
    for (i, part) in parts.iter().enumerate() {
        let comma = if i + 1 < parts.len() { "," } else { "" };
        if part.len() + 1 > room || part.contains('\n') {
            out += &new_line;
            room = WIDE - deep;
        }
        out += part;
        out += comma;
        room = match part.contains('\n') {
            true => 0,
            false => room.saturating_sub(part.len() + 1),
        };
    }
    format!("{out}\n{}{}", " ".repeat(deep), &flat[flat.len() - 1..])
}

/// A line of the book: `tv GET /api/v1/me [Header: value] {"a":"body"}`.
struct Asked<'a> {
    who: &'a str,
    method: &'a str,
    path: &'a str,
    headers: Vec<(&'a str, &'a str)>,
    body: &'a str,
}

/// The `[Header: value]`s `s` starts with, and what comes after them.
fn read_headers(mut s: &str) -> (Vec<(&str, &str)>, &str) {
    let mut headers = Vec::new();
    while let Some((h, after)) = s.strip_prefix('[').and_then(|r| r.split_once(']')) {
        headers.push(h.split_once(": ").expect("[Header: value]"));
        s = after.trim_start();
    }
    (headers, s)
}

fn read_line(line: &str) -> Asked<'_> {
    let mut words = line.splitn(4, ' ');
    let mut word = || words.next().unwrap_or("");
    let (who, method, path) = (word(), word(), word());
    let (headers, body) = read_headers(word());
    Asked {
        who,
        method,
        path,
        headers,
        body,
    }
}

fn ask(home: &Home, names: &Names, q: &Asked) -> Resp {
    let key = match q.who {
        "anyone" | "browser" => None,
        "tv" => Some(TV.to_string()),
        "admin" => Some(ADMIN.to_string()),
        new => Some(names.real(new)),
    };
    let bearer = key.map(|k| format!("Bearer {k}"));
    let mut headers = q.headers.clone();
    headers.extend(bearer.iter().map(|b| ("Authorization", b.as_str())));
    let cookie = format!("mc_session={ADMIN}");
    if q.who == "browser" {
        headers.push(("Cookie", &cookie));
    }
    if q.method == "POST" {
        headers.push(("Content-Type", "application/json"));
    }
    let (path, body) = (names.real(q.path), names.real(q.body));
    request(home.http.addr(), q.method, &path, &headers, body.as_bytes())
}

/// The status and any headers worth a look, then the body; `book` is what was said before.
fn answer(names: &mut Names, book: &str, method: &str, r: &Resp) -> String {
    let was_body =
        read_headers(book.trim_start_matches(|c: char| c == ' ' || c.is_ascii_digit())).1;
    let was_head = book[..book.len() - was_body.len()].trim();
    let mut head = r.status.to_string();
    let body = match json::parse(r.text().trim()) {
        Ok(v) => v,
        Err(_) if r.body.starts_with(b"<!doctype html") => "the web page".into(),
        Err(_) if r.body.len() < 300 && r.body.is_ascii() => r.text().as_str().into(),
        Err(_) => {
            let sum = &hex(&sha256(&r.body))[..12];
            format!("{} bytes, {sum}", r.body.len()).as_str().into()
        }
    };
    let is_json = r.header("Content-Type") == Some("application/json");
    if is_json {
        // They can hold keys and what someone watched.
        assert_eq!(r.header("Cache-Control"), Some("no-store"), "{head}");
    }
    for (k, v) in &r.headers {
        let usual = match k.as_str() {
            "Content-Length" => method != "HEAD",
            "Content-Type" | "Cache-Control" => is_json,
            k => k == "Connection",
        };
        if !usual {
            head += &format!(" [{k}: {v}]");
        }
    }
    let head = match names.fits(was_head, &head) {
        true => was_head.to_string(),
        false => names.named(&head),
    };
    let was = json::parse(was_body).ok();
    format!("  {head} {}", lay_out(&names.told(was.as_ref(), body), 2))
}

/// Asks everything in the book, in order, and gives back the book with today's answers.
fn walk(home: &Home, book: &str) -> String {
    let named = |name: &str, real: String| (format!("<{name}>"), real);
    let tv = server::doors::auth::hash_token(TV);
    let mut names = Names(vec![
        named("home", home.lib.dir.to_string_lossy().into_owned()),
        named("a-film", path_id(FILM)),
        named("made-up-film", MADE_UP_FILM.into()),
        named("arrival", path_id(ARRIVAL)),
        named("sicario", path_id(SICARIO)),
        named("dark", path_id("TV Shows/Dark")),
        named("episode-1", path_id(EP1)),
        named("episode-2", path_id(EP2)),
        named("tv-key-id", tv[..16].to_string()),
        named("version", env!("CARGO_PKG_VERSION").into()),
        named("64-kib", "y".repeat(64 << 10)),
    ]);
    let mut out = Vec::new();
    for block in book.trim_end().split("\n\n") {
        let notes: String = block
            .split_inclusive('\n')
            .take_while(|l| l.starts_with('#'))
            .collect();
        let asked = &block[notes.len()..];
        if asked.is_empty() {
            out.push(block.to_string());
            continue;
        }
        let (line, was) = asked.split_once('\n').unwrap_or((asked, ""));
        let q = read_line(line);
        let r = ask(home, &names, &q);
        let now = answer(&mut names, was, q.method, &r);
        out.push(format!("{notes}{line}\n{now}"));
    }
    out.join("\n\n") + "\n"
}

#[test]
fn every_door_says_what_the_book_says() {
    let at = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/doors.txt");
    let book = std::fs::read_to_string(&at).unwrap();
    let home = home();
    let now = walk(&home, &book);
    if std::env::var_os("DOORS_RECORD").is_some() {
        return std::fs::write(&at, now).unwrap();
    }
    let mut wrong = String::new();
    for (was, now) in book.trim_end().split("\n\n").zip(now.split("\n\n")) {
        if was != now.trim_end() {
            wrong += &format!("\n--- the book\n{was}\n--- today\n{now}\n");
        }
    }
    assert!(wrong.is_empty(), "{wrong}\nMeant? See the top of doors.rs.");

    // What was deleted is gone, and nothing else is.
    let here = |f: &&str| home.lib.root.join(f).exists();
    let left: Vec<_> = [FILM, ARRIVAL, SICARIO, EP1, EP2]
        .into_iter()
        .filter(here)
        .collect();
    assert_eq!(left, [ARRIVAL, EP1, EP2]);
}

/// The book has a line for every door, asked by the least trusted who may.
#[test]
fn the_book_and_the_list_of_doors_agree_on_who_may_ask() {
    let book = include_str!("../data/doors.txt");
    let rank = |who: &str| ["anyone", "tv", "admin"].iter().position(|w| *w == who);
    let same = |address: &str, path: &str| {
        let path = path.split('?').next().unwrap();
        let (a, p) = (address.split('/'), path.split('/'));
        a.clone().count() == p.clone().count()
            && a.zip(p).all(|(a, p)| a.starts_with('{') || a == p)
    };
    let asked: Vec<Asked> = book
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with(['#', ' ']))
        .map(read_line)
        .collect();
    for d in DOORS {
        let here = asked.iter().filter(|q| {
            let first = DOORS.iter().find(|d| same(d.address, q.path));
            q.method == d.method && first.is_some_and(|f| f.address == d.address)
        });
        let least = here.filter_map(|q| rank(q.who)).min();
        let may = match d.who {
            May::Anyone | May::AnyoneAtHome => 0,
            May::Paired | May::PairedAtHome => 1,
            May::Admin => 2,
        };
        assert_eq!(least, Some(may), "{} {}", d.method, d.address);
    }
}

/// Everyone the entrance must turn away, at every door there is.
#[test]
fn no_door_opens_to_those_it_should_not() {
    let lib = Library::new();
    let state = lib.dir.join("state");
    pair_devices(&state, HOUSEHOLD);
    let serve = |tailnet| {
        lib.serve_with(|c| {
            c.state = Some(state.clone());
            c.tailnet_admin = tailnet;
        })
    };
    let (closed, core) = (serve(false), serve(true));
    let knock = |core: &Handle, from: &str, method: &str, path: &str, extra: &[(&str, &str)]| {
        let headers = [("content-type", "application/json")];
        let headers = extra.iter().chain(&headers);
        let req = Request {
            method: method.into(),
            path: path.into(),
            query: vec![],
            headers: headers
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: b"{}".to_vec(),
            peer: from.parse().unwrap(),
        };
        handle(core, core.addr(), &req)
    };
    let (sofa, tailscale, internet) = ("10.0.0.5", "100.64.0.7", "203.0.113.9");
    let bearer = |key: &str| format!("Bearer {key}");
    let (tv, admin, wrong) = (bearer(TV), bearer(ADMIN), bearer("mc_wrong"));
    let (tv, admin) = (("authorization", &*tv), ("authorization", &*admin));

    for d in DOORS {
        let path = d.address.replace(['{', '}'], "");
        let is = |r: server::doors::http::Response, status: u16| {
            assert_eq!(r.status, status, "{} {path}", d.method);
            r
        };
        let ask = |from, extra: &[_]| knock(&core, from, d.method, &path, extra);
        is(ask(internet, &[admin]), 403);
        is(knock(&closed, tailscale, d.method, &path, &[admin]), 403);
        let stays_home = matches!(d.who, May::AnyoneAtHome | May::PairedAtHome);
        let needs_key = !matches!(d.who, May::Anyone | May::AnyoneAtHome);
        if stays_home {
            is(ask(tailscale, &[admin]), 403);
        } else if needs_key {
            is(ask(tailscale, &[]), 401);
        }
        if needs_key {
            for key in ["", "not-a-key", &wrong] {
                is(ask(sofa, &[("authorization", key)]), 401);
            }
        }
        if d.who == May::Admin {
            is(ask(sofa, &[tv]), 403);
        }
        is(ask(sofa, &[admin, ("host", "films.example.com")]), 421);
        if d.method == "POST" {
            is(ask(sofa, &[admin, ("sec-fetch-site", "cross-site")]), 403);
            is(ask(sofa, &[("content-type", "text/plain"), admin]), 415);
        }
        let r = is(knock(&core, sofa, "DELETE", &path, &[admin]), 405);
        let allow = r.headers.iter().find(|(k, _)| k == "Allow");
        assert!(allow.unwrap().1.contains(d.method), "{path}");
    }
}
