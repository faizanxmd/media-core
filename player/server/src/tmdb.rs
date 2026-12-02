//! Live TMDB metadata and image caching, writing the exact same JSON files as
//! `engine/tmdb.go` (`<state>/tmdb/{matches,movies,shows,seasons}.json` and
//! `<state>/tmdb/img/{size}_{file}`).
//!
//! Zero external HTTP/TLS crates: `http://` (used by offline tests) runs over stdlib
//! `TcpStream`, and `https://` shells out to `curl` with a 20 s timeout.

use crate::catalog::{write_atomic_private, Catalog};
use crate::json::{self, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_API_BASE: &str = "https://api.themoviedb.org/3";
const DEFAULT_IMG_BASE: &str = "https://image.tmdb.org/t/p";
/// Matches `tmetaVersion` in `engine/tmdb.go`.
const TMETA_VERSION: i64 = 5;

pub struct Tmdb {
    dir: PathBuf,
    key: String,
    api_base: String,
    img_base: String,
    mu: Mutex<()>,
}

impl Tmdb {
    pub fn new(state_dir: &Path, key: String) -> Tmdb {
        Tmdb {
            dir: state_dir.join("tmdb"),
            key: key.trim().to_string(),
            api_base: DEFAULT_API_BASE.to_string(),
            img_base: DEFAULT_IMG_BASE.to_string(),
            mu: Mutex::new(()),
        }
    }

    /// Overrides the API and image base URLs (for deterministic offline tests).
    pub fn with_bases(mut self, api_base: impl Into<String>, img_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self.img_base = img_base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn configured(&self) -> bool {
        !self.key.is_empty()
    }

    /// Reads `<state>/tmdb.key` if present.
    pub fn load_key(state_dir: &Path) -> Option<String> {
        let s = std::fs::read_to_string(state_dir.join("tmdb.key")).ok()?;
        let s = s.trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    /// Returns the cached image path, fetching and caching it from TMDB if not yet on disk.
    pub fn fetch_image(&self, size: &str, file: &str) -> Option<PathBuf> {
        let img_dir = self.dir.join("img");
        let dest = img_dir.join(format!("{size}_{file}"));
        if dest.is_file() {
            return Some(dest);
        }
        let url = format!("{}/{size}/{file}", self.img_base);
        let bytes = fetch_bytes(&url, None).ok()?;
        if bytes.is_empty() {
            return None;
        }
        write_atomic_private(&dest, &bytes).ok()?;
        Some(dest)
    }

    /// Fetches missing or stale metadata for movies, shows and seasons in `catalog`,
    /// saving updated cache files atomically. Returns the number of titles/seasons fetched.
    pub fn sync_catalog(&self, catalog: &Catalog) -> usize {
        if !self.configured() {
            return 0;
        }
        let _guard = self.mu.lock().unwrap_or_else(|p| p.into_inner());
        let _ = std::fs::create_dir_all(self.dir.join("img"));

        let mut matches = read_map(&self.dir.join("matches.json"));
        let mut movies = read_map(&self.dir.join("movies.json"));
        let mut shows = read_map(&self.dir.join("shows.json"));
        let mut seasons = read_map(&self.dir.join("seasons.json"));

        let mut updated = 0usize;
        let now = unix_now() as f64;

        for &mi in &catalog.movies {
            let it = catalog.item(mi);
            let folder = it.folder();
            if folder.is_empty() {
                continue;
            }
            let tid = match matches.get(folder) {
                Some(m) => m.n("id") as i64,
                None => {
                    let found = self.search_movie(&it.title, it.year).unwrap_or(0);
                    let mut m = Value::obj();
                    m.push("id", found);
                    m.push("at", now);
                    matches.insert(folder.to_string(), m);
                    updated += 1;
                    found
                }
            };
            if tid > 0 {
                let key = tid.to_string();
                let fresh = movies
                    .get(&key)
                    .is_some_and(|v| v.n("v") as i64 >= TMETA_VERSION);
                if !fresh {
                    if let Some(meta) = self.fetch_movie(tid) {
                        movies.insert(key, meta);
                        updated += 1;
                    }
                }
            }
        }

        for &si in &catalog.shows {
            let show = catalog.item(si);
            let folder = show.folder();
            if folder.is_empty() {
                continue;
            }
            let tid = match matches.get(folder) {
                Some(m) => m.n("id") as i64,
                None => {
                    let found = self.search_tv(&show.title, show.year).unwrap_or(0);
                    let mut m = Value::obj();
                    m.push("id", found);
                    m.push("at", now);
                    matches.insert(folder.to_string(), m);
                    updated += 1;
                    found
                }
            };
            if tid > 0 {
                let key = tid.to_string();
                let fresh = shows
                    .get(&key)
                    .is_some_and(|v| v.n("v") as i64 >= TMETA_VERSION);
                if !fresh {
                    if let Some(meta) = self.fetch_show(tid) {
                        shows.insert(key, meta);
                        updated += 1;
                    }
                }
                for &sni in &show.seasons {
                    let sn = catalog.item(sni);
                    let skey = format!("{tid}/{}", sn.season);
                    if let std::collections::hash_map::Entry::Vacant(e) = seasons.entry(skey) {
                        if let Some(sm) = self.fetch_season(tid, sn.season, now) {
                            e.insert(sm);
                            updated += 1;
                        }
                    }
                }
            }
        }

        if updated > 0 {
            save_map(&self.dir.join("matches.json"), &matches);
            save_map(&self.dir.join("movies.json"), &movies);
            save_map(&self.dir.join("shows.json"), &shows);
            save_map(&self.dir.join("seasons.json"), &seasons);
        }
        updated
    }

    fn get_json(&self, path: &str, params: &[(&str, String)]) -> Option<Value> {
        let mut qs: Vec<String> = params
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("{k}={}", url_encode(v)))
            .collect();
        let bearer = if self.key.len() > 40 {
            Some(self.key.as_str())
        } else {
            qs.push(format!("api_key={}", url_encode(&self.key)));
            None
        };
        let url = if qs.is_empty() {
            format!("{}{path}", self.api_base)
        } else {
            format!("{}{path}?{}", self.api_base, qs.join("&"))
        };
        let bytes = fetch_bytes(&url, bearer).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        json::parse(text).ok()
    }

    fn search_movie(&self, title: &str, year: i32) -> Option<i64> {
        let mut params = vec![("query", title.to_string())];
        if year > 0 {
            params.push(("year", year.to_string()));
        }
        let v = self.get_json("/search/movie", &params)?;
        let id = v
            .get("results")
            .and_then(|r| r.arr().first())
            .map(|r| r.n("id") as i64)
            .unwrap_or(0);
        if id > 0 {
            return Some(id);
        }
        if year > 0 {
            let v2 = self.get_json("/search/movie", &[("query", title.to_string())])?;
            let id2 = v2
                .get("results")
                .and_then(|r| r.arr().first())
                .map(|r| r.n("id") as i64)
                .unwrap_or(0);
            if id2 > 0 {
                return Some(id2);
            }
        }
        None
    }

    fn search_tv(&self, title: &str, year: i32) -> Option<i64> {
        let mut params = vec![("query", title.to_string())];
        if year > 0 {
            params.push(("first_air_date_year", year.to_string()));
        }
        let v = self.get_json("/search/tv", &params)?;
        let id = v
            .get("results")
            .and_then(|r| r.arr().first())
            .map(|r| r.n("id") as i64)
            .unwrap_or(0);
        if id > 0 {
            return Some(id);
        }
        if year > 0 {
            let v2 = self.get_json("/search/tv", &[("query", title.to_string())])?;
            let id2 = v2
                .get("results")
                .and_then(|r| r.arr().first())
                .map(|r| r.n("id") as i64)
                .unwrap_or(0);
            if id2 > 0 {
                return Some(id2);
            }
        }
        None
    }

    fn fetch_movie(&self, id: i64) -> Option<Value> {
        let v = self.get_json(
            &format!("/movie/{id}"),
            &[
                ("append_to_response", "credits,release_dates,images".into()),
                ("include_image_language", "en,null".into()),
            ],
        )?;
        let mut m = Value::obj();
        m.push("tmdb", id);
        push_nonempty(&mut m, "title", v.s("title"));
        let date = v.s("release_date");
        if let Some(y) = year_of(date) {
            m.push("year", y);
        }
        push_nonempty(&mut m, "overview", v.s("overview"));
        push_nonempty(&mut m, "tagline", v.s("tagline"));
        push_nonempty(&mut m, "poster", v.s("poster_path"));
        push_nonempty(&mut m, "backdrop", v.s("backdrop_path"));
        if let Some(logo) = pick_logo(&v) {
            m.push("logo", logo);
        }
        let rating = (v.n("vote_average") * 10.0).round() / 10.0;
        if rating > 0.0 {
            m.push("rating", rating);
        }
        let genres = names_of(v.get("genres"));
        if !genres.is_empty() {
            m.push("genres", Value::Arr(genres));
        }
        if let Some(credits) = v.get("credits") {
            let cast = extract_cast(credits);
            if !cast.is_empty() {
                m.push("cast", Value::Arr(cast));
            }
            let dirs = extract_crew(credits, "Director");
            if !dirs.is_empty() {
                m.push("director", Value::Arr(dirs));
            }
            let music = extract_crew(credits, "Original Music Composer");
            if !music.is_empty() {
                m.push("music", Value::Arr(music));
            }
        }
        let runtime = v.n("runtime") as i64;
        if runtime > 0 {
            m.push("runtime", runtime);
        }
        if let Some(cert) = movie_cert(&v) {
            m.push("cert", cert);
        }
        push_nonempty(&mut m, "date", date);
        if let Some(studio) = v
            .get("production_companies")
            .and_then(|c| c.arr().first())
            .map(|c| c.s("name"))
            .filter(|s| !s.is_empty())
        {
            m.push("studio", studio);
        }
        m.push("v", TMETA_VERSION);
        Some(m)
    }

    fn fetch_show(&self, id: i64) -> Option<Value> {
        let v = self.get_json(
            &format!("/tv/{id}"),
            &[
                (
                    "append_to_response",
                    "credits,content_ratings,images".into(),
                ),
                ("include_image_language", "en,null".into()),
            ],
        )?;
        let mut m = Value::obj();
        m.push("tmdb", id);
        push_nonempty(&mut m, "title", v.s("name"));
        let date = v.s("first_air_date");
        if let Some(y) = year_of(date) {
            m.push("year", y);
        }
        push_nonempty(&mut m, "overview", v.s("overview"));
        push_nonempty(&mut m, "tagline", v.s("tagline"));
        push_nonempty(&mut m, "poster", v.s("poster_path"));
        push_nonempty(&mut m, "backdrop", v.s("backdrop_path"));
        if let Some(logo) = pick_logo(&v) {
            m.push("logo", logo);
        }
        let rating = (v.n("vote_average") * 10.0).round() / 10.0;
        if rating > 0.0 {
            m.push("rating", rating);
        }
        let genres = names_of(v.get("genres"));
        if !genres.is_empty() {
            m.push("genres", Value::Arr(genres));
        }
        if let Some(credits) = v.get("credits") {
            let cast = extract_cast(credits);
            if !cast.is_empty() {
                m.push("cast", Value::Arr(cast));
            }
            let music = extract_crew(credits, "Original Music Composer");
            if !music.is_empty() {
                m.push("music", Value::Arr(music));
            }
        }
        let creators = names_of(v.get("created_by"));
        if !creators.is_empty() {
            m.push("creator", Value::Arr(creators));
        }
        if let Some(rt) = v
            .get("episode_run_time")
            .and_then(|r| r.arr().first())
            .and_then(Value::num)
            .map(|n| n as i64)
            .filter(|&n| n > 0)
        {
            m.push("runtime", rt);
        }
        if let Some(cert) = tv_cert(&v) {
            m.push("cert", cert);
        }
        push_nonempty(&mut m, "date", date);
        if let Some(studio) = v
            .get("networks")
            .and_then(|c| c.arr().first())
            .map(|c| c.s("name"))
            .filter(|s| !s.is_empty())
        {
            m.push("studio", studio);
        }
        push_nonempty(&mut m, "status", v.s("status"));
        m.push("v", TMETA_VERSION);
        Some(m)
    }

    fn fetch_season(&self, show_id: i64, season: i32, now: f64) -> Option<Value> {
        let v = self.get_json(&format!("/tv/{show_id}/season/{season}"), &[])?;
        let mut sm = Value::obj();
        push_nonempty(&mut sm, "title", v.s("name"));
        push_nonempty(&mut sm, "overview", v.s("overview"));
        push_nonempty(&mut sm, "poster", v.s("poster_path"));
        push_nonempty(&mut sm, "date", v.s("air_date"));
        sm.push("at", now);

        let mut eps = Value::obj();
        if let Some(arr) = v.get("episodes") {
            for ep in arr.arr() {
                let n = ep.n("episode_number") as i64;
                if n <= 0 {
                    continue;
                }
                let mut em = Value::obj();
                push_nonempty(&mut em, "title", ep.s("name"));
                push_nonempty(&mut em, "overview", ep.s("overview"));
                push_nonempty(&mut em, "still", ep.s("still_path"));
                push_nonempty(&mut em, "date", ep.s("air_date"));
                let rt = ep.n("runtime") as i64;
                if rt > 0 {
                    em.push("runtime", rt);
                }
                let rating = (ep.n("vote_average") * 10.0).round() / 10.0;
                if rating > 0.0 {
                    em.push("rating", rating);
                }
                eps.push(&n.to_string(), em);
            }
        }
        sm.push("episodes", eps);
        Some(sm)
    }
}

// ---------- TMDB response helpers ----------

fn push_nonempty(obj: &mut Value, k: &str, v: &str) {
    if !v.is_empty() {
        obj.push(k, v);
    }
}

fn year_of(date: &str) -> Option<i64> {
    date.get(..4)?.parse::<i64>().ok().filter(|&y| y > 1800)
}

fn names_of(v: Option<&Value>) -> Vec<Value> {
    v.map(Value::arr)
        .unwrap_or_default()
        .iter()
        .map(|e| e.s("name"))
        .filter(|s| !s.is_empty())
        .map(Value::from)
        .collect()
}

fn extract_cast(credits: &Value) -> Vec<Value> {
    credits
        .get("cast")
        .map(Value::arr)
        .unwrap_or_default()
        .iter()
        .take(12)
        .filter(|c| !c.s("name").is_empty())
        .map(|c| {
            let mut p = Value::obj();
            p.push("name", c.s("name"));
            push_nonempty(&mut p, "role", c.s("character"));
            push_nonempty(&mut p, "photo", c.s("profile_path"));
            p
        })
        .collect()
}

fn extract_crew(credits: &Value, job: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for c in credits.get("crew").map(Value::arr).unwrap_or_default() {
        if c.s("job") == job {
            let name = c.s("name");
            if !name.is_empty() && !out.iter().any(|v: &Value| v.str() == Some(name)) {
                out.push(Value::from(name));
            }
        }
    }
    out
}

fn pick_logo(v: &Value) -> Option<String> {
    let logos = v.get("images")?.get("logos")?.arr();
    logos
        .iter()
        .find(|l| l.s("iso_639_1") == "en" && !l.s("file_path").is_empty())
        .or_else(|| logos.iter().find(|l| !l.s("file_path").is_empty()))
        .map(|l| l.s("file_path").to_string())
}

fn movie_cert(v: &Value) -> Option<String> {
    let results = v.get("release_dates")?.get("results")?.arr();
    for country in ["IN", "US", "GB"] {
        if let Some(entry) = results.iter().find(|r| r.s("iso_3166_1") == country) {
            for rd in entry
                .get("release_dates")
                .map(Value::arr)
                .unwrap_or_default()
            {
                let c = rd.s("certification").trim();
                if !c.is_empty() {
                    return Some(c.to_string());
                }
            }
        }
    }
    None
}

fn tv_cert(v: &Value) -> Option<String> {
    let results = v.get("content_ratings")?.get("results")?.arr();
    for country in ["IN", "US", "GB"] {
        if let Some(entry) = results.iter().find(|r| r.s("iso_3166_1") == country) {
            let r = entry.s("rating").trim();
            if !r.is_empty() {
                return Some(r.to_string());
            }
        }
    }
    None
}

// ---------- cache file I/O ----------

fn read_map(path: &Path) -> HashMap<String, Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    match json::parse(&raw) {
        Ok(Value::Obj(m)) => m.into_iter().collect(),
        _ => HashMap::new(),
    }
}

fn save_map(path: &Path, map: &HashMap<String, Value>) {
    let mut pairs: Vec<(String, Value)> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let raw = Value::Obj(pairs).to_json();
    let _ = write_atomic_private(path, raw.as_bytes());
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------- lightweight HTTP/HTTPS GET ----------

fn fetch_bytes(url: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    if let Some(rest) = url.strip_prefix("http://") {
        fetch_http(rest, bearer)
    } else if url.starts_with("https://") {
        fetch_https_curl(url, bearer)
    } else {
        Err(std::io::Error::other("unsupported URL scheme"))
    }
}

fn fetch_https_curl(url: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    // Pass URL and Authorization via stdin (`--config -`) so the API key never appears in `ps`.
    let mut cfg = format!("url = \"{}\"\n", url.replace('"', "\\\""));
    if let Some(tok) = bearer {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            tok.replace('"', "\\\"")
        ));
    }
    let mut child = Command::new("curl")
        .args(["-fsSL", "--max-time", "20", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(std::io::Error::other("curl request failed"));
    }
    Ok(out.stdout)
}

fn fetch_http(rest: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    const MAX_RESP: usize = 16 << 20;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr_str = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    };
    let sock_addr = addr_str
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("cannot resolve host"))?;
    let mut sock = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(5))?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    sock.set_write_timeout(Some(Duration::from_secs(10)))?;

    // HTTP/1.0 avoids Transfer-Encoding: chunked on Connection: close responses.
    let mut req = format!("GET {path} HTTP/1.0\r\nHost: {hostport}\r\nConnection: close\r\n");
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes())?;

    let mut reader = BufReader::new(sock);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) {
        return Err(std::io::Error::other(format!("HTTP {code}")));
    }
    let mut content_len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().ok();
            }
        }
    }
    let mut body = Vec::new();
    match content_len {
        Some(n) if n <= MAX_RESP => {
            body.resize(n, 0);
            reader.read_exact(&mut body)?;
        }
        Some(_) => return Err(std::io::Error::other("response too large")),
        None => {
            reader.take(MAX_RESP as u64).read_to_end(&mut body)?;
        }
    }
    Ok(body)
}
