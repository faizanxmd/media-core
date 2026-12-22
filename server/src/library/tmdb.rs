//! Live TMDB metadata and image caching, writing the exact same JSON files as
//! the first server (`<state>/tmdb/{matches,movies,shows,seasons}.json` and
//! `<state>/tmdb/img/{size}_{file}`).
//!
//! Zero external HTTP/TLS crates: `http://` (used by offline tests) runs over stdlib
//! `TcpStream`, and `https://` shells out to `curl` with a 20 s timeout.

use crate::json::{self, Value};
use crate::library::catalog::{write_atomic_private, Catalog, Kind};
use crate::library::names::norm_title;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_API_BASE: &str = "https://api.themoviedb.org/3";
const DEFAULT_IMG_BASE: &str = "https://image.tmdb.org/t/p";
/// The version the first server wrote (`tmetaVersion`).
const TMETA_VERSION: i64 = 5;
/// Shows also keep TMDB's season list and last aired episode (for missing episodes).
const SHOW_VERSION: i64 = 6;
/// How often a show still airing has its details and seasons looked up again.
const AIRING_RECHECK: f64 = 3.0 * 86400.0;

pub struct Tmdb {
    dir: PathBuf,
    key: String,
    api_base: String,
    img_base: String,
    mu: Mutex<()>,
    /// Requests that got no answer since `take_failures` last looked.
    failures: AtomicUsize,
    search_cache: Mutex<HashMap<String, (Vec<Value>, std::time::Instant)>>,
    /// Title pages, keyed by (is_show, id).
    details_cache: Mutex<HashMap<(bool, i64), (Value, std::time::Instant)>>,
}

/// Result of a TMDB title search: distinguishes a genuine empty/unmatched answer from a
/// transient network/DNS/5xx/timeout failure (`NoAnswer`) so outages never poison `matches.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchOutcome {
    Matched(i64),
    NotFound,
    NoAnswer,
}

impl Tmdb {
    pub fn new(state_dir: &Path, key: String) -> Tmdb {
        Tmdb {
            dir: state_dir.join("tmdb"),
            key: key.trim().to_string(),
            api_base: DEFAULT_API_BASE.to_string(),
            img_base: DEFAULT_IMG_BASE.to_string(),
            mu: Mutex::new(()),
            failures: AtomicUsize::new(0),
            search_cache: Mutex::new(HashMap::new()),
            details_cache: Mutex::new(Default::default()),
        }
    }

    /// Overrides the API and image base URLs (for deterministic offline tests).
    pub fn with_bases(mut self, api_base: impl Into<String>, img_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self.img_base = img_base.into().trim_end_matches('/').to_string();
        self
    }

    /// How many requests failed (no answer, or not JSON) since the last call.
    pub fn take_failures(&self) -> usize {
        self.failures.swap(0, Ordering::Relaxed)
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
    /// saving updated cache files atomically. Never holds `mu` across network calls, and
    /// never caches transient outages as `0`. Returns the number of titles/seasons fetched.
    pub fn sync_catalog(&self, catalog: &Catalog) -> usize {
        self.sync_catalog_unless(catalog, &|| false)
    }

    pub(crate) fn sync_catalog_unless(&self, catalog: &Catalog, busy: &dyn Fn() -> bool) -> usize {
        if !self.configured() {
            return 0;
        }
        let (mut matches, mut movies, mut shows, mut seasons) = {
            let _guard = self.mu.lock().unwrap_or_else(|p| p.into_inner());
            let _ = std::fs::create_dir_all(self.dir.join("img"));
            (
                read_map(&self.dir.join("matches.json")),
                read_map(&self.dir.join("movies.json")),
                read_map(&self.dir.join("shows.json")),
                read_map(&self.dir.join("seasons.json")),
            )
        };

        let mut new_matches: HashMap<String, Value> = HashMap::new();
        let mut new_movies: HashMap<String, Value> = HashMap::new();
        let mut new_shows: HashMap<String, Value> = HashMap::new();
        let mut new_seasons: HashMap<String, Value> = HashMap::new();

        let mut updated = 0usize;
        let now = unix_now() as f64;

        for &mi in &catalog.movies {
            if busy() {
                break;
            }
            let it = catalog.item(mi);
            let folder = it.folder();
            if folder.is_empty() {
                continue;
            }
            let tid = match matches.get(folder) {
                Some(m) => m.n("id") as i64,
                None => match self.search_movie(&it.title, it.year) {
                    SearchOutcome::Matched(found) => {
                        let mut m = Value::obj();
                        m.push("id", found);
                        m.push("at", now);
                        matches.insert(folder.to_string(), m.clone());
                        new_matches.insert(folder.to_string(), m);
                        updated += 1;
                        found
                    }
                    SearchOutcome::NotFound => {
                        let mut m = Value::obj();
                        m.push("id", 0i64);
                        m.push("at", now);
                        matches.insert(folder.to_string(), m.clone());
                        new_matches.insert(folder.to_string(), m);
                        updated += 1;
                        0
                    }
                    SearchOutcome::NoAnswer => 0,
                },
            };
            if tid > 0 {
                let key = tid.to_string();
                let fresh = movies
                    .get(&key)
                    .is_some_and(|v| v.n("v") as i64 >= TMETA_VERSION);
                if !fresh {
                    if let Some(meta) = self.fetch_movie(tid) {
                        movies.insert(key.clone(), meta.clone());
                        new_movies.insert(key, meta);
                        updated += 1;
                    }
                }
            }
        }

        for &si in &catalog.shows {
            if busy() {
                break;
            }
            let show = catalog.item(si);
            let folder = show.folder();
            if folder.is_empty() {
                continue;
            }
            let tid = match matches.get(folder) {
                Some(m) => m.n("id") as i64,
                None => match self.search_tv(&show.title, show.year) {
                    SearchOutcome::Matched(found) => {
                        let mut m = Value::obj();
                        m.push("id", found);
                        m.push("at", now);
                        matches.insert(folder.to_string(), m.clone());
                        new_matches.insert(folder.to_string(), m);
                        updated += 1;
                        found
                    }
                    SearchOutcome::NotFound => {
                        let mut m = Value::obj();
                        m.push("id", 0i64);
                        m.push("at", now);
                        matches.insert(folder.to_string(), m.clone());
                        new_matches.insert(folder.to_string(), m);
                        updated += 1;
                        0
                    }
                    SearchOutcome::NoAnswer => 0,
                },
            };
            if tid > 0 {
                let key = tid.to_string();
                let airing = shows.get(&key).is_some_and(still_airing);
                let fresh = shows.get(&key).is_some_and(|v| {
                    v.n("v") as i64 >= SHOW_VERSION && !(airing && now - v.n("at") > AIRING_RECHECK)
                });
                if !fresh {
                    if let Some(meta) = self.fetch_show(tid, now) {
                        shows.insert(key.clone(), meta.clone());
                        new_shows.insert(key, meta);
                        updated += 1;
                    }
                }
                for &sni in &show.seasons {
                    if busy() {
                        break;
                    }
                    let sn = catalog.item(sni);
                    let skey = format!("{tid}/{}", sn.season);
                    let stale = seasons
                        .get(&skey)
                        .is_none_or(|s| airing && now - s.n("at") > AIRING_RECHECK);
                    if stale {
                        if let Some(sm) = self.fetch_season(tid, sn.season, now) {
                            seasons.insert(skey.clone(), sm.clone());
                            new_seasons.insert(skey, sm);
                            updated += 1;
                        }
                    }
                }
            }
        }

        if updated > 0 {
            let _guard = self.mu.lock().unwrap_or_else(|p| p.into_inner());
            if !new_matches.is_empty() {
                let path = self.dir.join("matches.json");
                let mut disk = read_map(&path);
                for (k, v) in new_matches {
                    // Never clobber a concurrent `pin()` written while sync was in flight.
                    disk.entry(k).or_insert(v);
                }
                save_map(&path, &disk);
            }
            if !new_movies.is_empty() {
                let path = self.dir.join("movies.json");
                let mut disk = read_map(&path);
                disk.extend(new_movies);
                save_map(&path, &disk);
            }
            if !new_shows.is_empty() {
                let path = self.dir.join("shows.json");
                let mut disk = read_map(&path);
                disk.extend(new_shows);
                save_map(&path, &disk);
            }
            if !new_seasons.is_empty() {
                let path = self.dir.join("seasons.json");
                let mut disk = read_map(&path);
                disk.extend(new_seasons);
                save_map(&path, &disk);
            }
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
        let got = fetch_bytes(&url, bearer)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|t| json::parse(&t).ok());
        if got.is_none() {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
        got
    }

    fn search_movie(&self, title: &str, year: i32) -> SearchOutcome {
        self.search_one(Kind::Movie, title, year)
    }

    fn search_tv(&self, title: &str, year: i32) -> SearchOutcome {
        self.search_one(Kind::Show, title, year)
    }

    /// The one result that really is this title: the name matches (or TMDB gave none to
    /// judge by) and the year is within one. Distinguishes a genuine miss (`NotFound`) from
    /// an outage (`NoAnswer`).
    fn search_one(&self, kind: Kind, title: &str, year: i32) -> SearchOutcome {
        let (path, year_key) = search_path(kind);
        let mut params = vec![("query", title.to_string())];
        if year > 0 {
            params.push((year_key, year.to_string()));
        }
        let Some(v) = self.get_json(path, &params) else {
            return SearchOutcome::NoAnswer;
        };
        if let Some(id) = pick(
            v.get("results").map(Value::arr).unwrap_or_default(),
            title,
            year,
        ) {
            return SearchOutcome::Matched(id);
        }
        if year > 0 {
            // Release years differ by country; a wider look still needs the name to match.
            let Some(v2) = self.get_json(path, &[("query", title.to_string())]) else {
                return SearchOutcome::NoAnswer;
            };
            if let Some(id) = pick(
                v2.get("results").map(Value::arr).unwrap_or_default(),
                title,
                year,
            ) {
                return SearchOutcome::Matched(id);
            }
        }
        SearchOutcome::NotFound
    }

    /// Candidates for a person to choose from: id, title, year, poster and overview.
    /// `None` when TMDB couldn't be asked.
    pub fn search(&self, kind: Kind, query: &str, year: i32) -> Option<Vec<Value>> {
        if !self.configured() || query.trim().is_empty() {
            return None;
        }
        let (path, year_key) = search_path(kind);
        let mut params = vec![("query", query.trim().to_string())];
        if year > 0 {
            params.push((year_key, year.to_string()));
        }
        let v = self.get_json(path, &params)?;
        let out = v
            .get("results")
            .map(Value::arr)
            .unwrap_or_default()
            .iter()
            .filter(|r| r.n("id") > 0.0)
            .take(12)
            .map(|r| {
                let (name, date) = result_name(r);
                let mut o = Value::obj();
                o.push("tmdb", r.n("id") as i64);
                o.push("title", name);
                if let Some(y) = year_of(date) {
                    o.push("year", y);
                }
                push_nonempty(&mut o, "poster", r.s("poster_path"));
                let ov: String = r.s("overview").chars().take(280).collect();
                push_nonempty(&mut o, "overview", &ov);
                o
            })
            .collect();
        Some(out)
    }

    /// Single-call TMDB search across movies and TV shows. Cached in memory for an hour.
    pub fn search_multi(&self, query: &str) -> Option<Vec<Value>> {
        if !self.configured() || query.trim().is_empty() {
            return None;
        }
        let key = format!(
            "multi:{}",
            query
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        );
        {
            let c = self.search_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((hits, when)) = c.get(&key) {
                if when.elapsed() < Duration::from_secs(3600) {
                    return Some(hits.clone());
                }
            }
        }
        let v = self.get_json("/search/multi", &[("query", query.trim().to_string())])?;
        let out: Vec<Value> = v
            .get("results")
            .map(Value::arr)
            .unwrap_or_default()
            .iter()
            .filter_map(|r| {
                let kind = match r.s("media_type") {
                    "movie" => "movie",
                    "tv" => "show",
                    _ => return None,
                };
                let id = r.n("id") as i64;
                if id <= 0 {
                    return None;
                }
                let (name, date) = result_name(r);
                let mut o = Value::obj();
                o.push("tmdb", id);
                o.push("kind", kind);
                o.push("title", name);
                if let Some(y) = year_of(date) {
                    o.push("year", y);
                }
                push_nonempty(&mut o, "poster", r.s("poster_path"));
                let ov: String = r.s("overview").chars().take(280).collect();
                push_nonempty(&mut o, "overview", &ov);
                Some(o)
            })
            .take(16)
            .collect();
        if !out.is_empty() {
            let mut c = self.search_cache.lock().unwrap_or_else(|p| p.into_inner());
            if c.len() >= 256 {
                if let Some(oldest) = c.iter().min_by_key(|(_, (_, t))| t).map(|(k, _)| k.clone()) {
                    c.remove(&oldest);
                }
            }
            c.insert(key, (out.clone(), std::time::Instant::now()));
        }
        Some(out)
    }

    fn verify_title(&self, guess: &Value) -> Option<Value> {
        let kind = match guess.s("kind") {
            "movie" => Kind::Movie,
            "show" => Kind::Show,
            _ => return None,
        };
        let title = guess.s("title").trim();
        if title.is_empty() || title.len() > 512 {
            return None;
        }
        let expected = norm_title(title);
        let rows = self.search(kind, title, guess.n("year") as i32)?;
        let mut row = rows
            .iter()
            .find(|r| norm_title(r.s("title")) == expected)
            .or_else(|| rows.iter().find(|r| same_title(r.s("title"), title)))?
            .clone();
        row.push("kind", kind.name());
        Some(row)
    }

    /// Cache verified searches in memory. Never hold a lock during network I/O.
    pub fn resolve_search(
        &self,
        query: &str,
        interpret: impl FnOnce() -> Option<Value>,
    ) -> Vec<Value> {
        let key = format!(
            "smart:{}",
            query
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        );
        let cache = || self.search_cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((hits, when)) = cache().get(&key) {
            if when.elapsed() < Duration::from_secs(3600) {
                return hits.clone();
            }
        }
        let Some(reply) = interpret() else {
            return vec![];
        };
        let guesses = reply.get("titles").map(Value::arr).unwrap_or_default();
        let mut hits = Vec::new();
        // Verify all returned titles in one parallel batch while preserving the model's order.
        std::thread::scope(|scope| {
            let jobs: Vec<_> = guesses
                .iter()
                .take(8)
                .map(|g| scope.spawn(move || self.verify_title(g)))
                .collect();
            for row in jobs.into_iter().filter_map(|j| j.join().ok().flatten()) {
                if !hits
                    .iter()
                    .any(|r: &Value| r.s("kind") == row.s("kind") && r.n("tmdb") == row.n("tmdb"))
                {
                    hits.push(row);
                }
            }
        });
        if !hits.is_empty() {
            let mut c = cache();
            if c.len() >= 256 {
                if let Some(oldest) = c.iter().min_by_key(|(_, (_, t))| t).map(|(k, _)| k.clone()) {
                    c.remove(&oldest);
                }
            }
            c.insert(key, (hits.clone(), std::time::Instant::now()));
        }
        hits
    }

    /// What a title page shows about a film or show, in or out of the library: names, year,
    /// overview, artwork paths, runtime, genres, credits, the original language's English
    /// name, the IMDb id, and a show's seasons with their episode counts. Kept an hour.
    /// `None` when TMDB couldn't be asked or doesn't know the id.
    pub fn details(&self, show: bool, id: i64) -> Option<Value> {
        if !self.configured() || id <= 0 {
            return None;
        }
        {
            let c = self.details_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((v, t)) = c.get(&(show, id)) {
                if t.elapsed() < std::time::Duration::from_secs(3600) {
                    return Some(v.clone());
                }
            }
        }
        let seg = if show { "tv" } else { "movie" };
        let v = self.get_json(
            &format!("/{seg}/{id}"),
            &[("append_to_response", "credits,external_ids".into())],
        )?;
        if v.n("id") as i64 != id {
            return None;
        }
        let (name, date) = result_name(&v);
        let mut m = Value::obj();
        m.push("tmdb", id);
        m.push("kind", if show { "show" } else { "movie" });
        push_nonempty(&mut m, "title", name);
        if let Some(y) = year_of(date) {
            m.push("year", y);
        }
        push_nonempty(&mut m, "overview", v.s("overview"));
        push_nonempty(&mut m, "poster", v.s("poster_path"));
        push_nonempty(&mut m, "backdrop", v.s("backdrop_path"));
        let runtime = if show {
            v.get("episode_run_time")
                .and_then(|r| r.arr().first())
                .and_then(Value::num)
                .unwrap_or(0.0) as i64
        } else {
            v.n("runtime") as i64
        };
        if runtime > 0 {
            m.push("runtime", runtime);
        }
        let genres = names_of(v.get("genres"));
        if !genres.is_empty() {
            m.push("genres", Value::Arr(genres));
        }
        if let Some(credits) = v.get("credits") {
            let cast: Vec<Value> = extract_cast(credits)
                .into_iter()
                .take(4)
                .map(|c| Value::from(c.s("name")))
                .collect();
            if !cast.is_empty() {
                m.push("cast", Value::Arr(cast));
            }
            let dirs = extract_crew(credits, "Director");
            if !dirs.is_empty() {
                m.push("director", Value::Arr(dirs));
            }
        }
        let creators = names_of(v.get("created_by"));
        if !creators.is_empty() {
            m.push("creator", Value::Arr(creators));
        }
        let lang = crate::torbox::releases::language_name(v.s("original_language"));
        push_nonempty(&mut m, "language", &lang);
        let imdb = v
            .get("external_ids")
            .map(|e| e.s("imdb_id"))
            .unwrap_or_else(|| v.s("imdb_id"))
            .trim();
        if imdb.starts_with("tt") && imdb.len() > 2 && imdb[2..].bytes().all(|b| b.is_ascii_digit())
        {
            m.push("imdb", imdb);
        }
        if show {
            let seasons: Vec<Value> = v
                .get("seasons")
                .map(Value::arr)
                .unwrap_or_default()
                .iter()
                .filter(|s| s.n("season_number") >= 1.0 && s.n("episode_count") >= 1.0)
                .map(|s| {
                    let mut o = Value::obj();
                    o.push("season", s.n("season_number") as i64);
                    o.push("episodes", s.n("episode_count") as i64);
                    push_nonempty(&mut o, "name", s.s("name"));
                    o
                })
                .collect();
            m.push("seasons", Value::Arr(seasons));
        }
        let mut c = self.details_cache.lock().unwrap_or_else(|p| p.into_inner());
        if c.len() > 200 {
            c.clear();
        }
        c.insert((show, id), (m.clone(), std::time::Instant::now()));
        Some(m)
    }

    /// Looks up the IMDb id (`tt...`) for a TMDB movie or TV show.
    pub fn imdb_id(&self, kind: Kind, tmdb_id: i64) -> Option<String> {
        if !self.configured() || tmdb_id <= 0 {
            return None;
        }
        let seg = match kind {
            Kind::Movie => "movie",
            Kind::Show | Kind::Season | Kind::Episode => "tv",
        };
        let path = format!("/{seg}/{tmdb_id}/external_ids");
        let v = self.get_json(&path, &[])?;
        let id = v.s("imdb_id").trim();
        if id.starts_with("tt") && id[2..].bytes().all(|b| b.is_ascii_digit()) {
            Some(id.to_string())
        } else {
            None
        }
    }

    /// Fetches TMDB movie metadata (poster, backdrop, overview, rating, cast, etc.) for a
    /// remote/TorBox movie by explicit `tmdb_id` or `(title, year)`, reusing the local `movies.json`
    /// cache when available.
    pub fn movie_meta_for(&self, title: &str, year: i32, tmdb_id: Option<i64>) -> Option<Value> {
        if !self.configured() {
            return None;
        }
        let id = match tmdb_id.filter(|&i| i > 0) {
            Some(id) => id,
            None => match self.search_movie(title, year) {
                SearchOutcome::Matched(id) => id,
                SearchOutcome::NotFound if title.contains(" Vol ") => {
                    match self.search_movie(&title.replace(" Vol ", " Vol. "), year) {
                        SearchOutcome::Matched(id) => id,
                        _ => return None,
                    }
                }
                _ => return None,
            },
        };
        let key = id.to_string();
        let path = self.dir.join("movies.json");
        {
            let _g = self.mu.lock().unwrap_or_else(|p| p.into_inner());
            let saved = read_map(&path);
            if let Some(m) = saved.get(&key) {
                if m.n("v") as i64 >= TMETA_VERSION {
                    return Some(crate::library::catalog::tmeta(m));
                }
            }
        }
        let m = self.fetch_movie(id)?;
        {
            let _g = self.mu.lock().unwrap_or_else(|p| p.into_inner());
            let mut saved = read_map(&path);
            saved.insert(key, m.clone());
            save_map(&path, &saved);
        }
        Some(crate::library::catalog::tmeta(&m))
    }

    /// Sets a film's or show's TMDB title by hand: its details (and the seasons given) are
    /// fetched now (without holding `mu` across the network), and the choice is kept through
    /// later syncs.
    pub fn pin(&self, folder: &str, kind: Kind, id: i64, seasons: &[i32]) -> Result<(), String> {
        if !self.configured() {
            return Err("TMDB has no key".into());
        }
        if folder.is_empty() || id <= 0 {
            return Err("nothing to match".into());
        }
        let now = unix_now() as f64;
        let no_answer = || "TMDB didn't answer; try again".to_string();
        let key = id.to_string();
        let (movie_meta, show_meta, season_metas) = match kind {
            Kind::Movie => (
                Some(self.fetch_movie(id).ok_or_else(no_answer)?),
                None,
                Vec::new(),
            ),
            Kind::Show => {
                let meta = self.fetch_show(id, now).ok_or_else(no_answer)?;
                let mut sm_list = Vec::new();
                for &n in seasons {
                    if let Some(sm) = self.fetch_season(id, n, now) {
                        sm_list.push((format!("{id}/{n}"), sm));
                    }
                }
                (None, Some(meta), sm_list)
            }
            _ => return Err("only films and shows are matched".into()),
        };

        let _guard = self.mu.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(meta) = movie_meta {
            let path = self.dir.join("movies.json");
            let mut movies = read_map(&path);
            movies.insert(key, meta);
            save_map(&path, &movies);
        } else if let Some(meta) = show_meta {
            let path = self.dir.join("shows.json");
            let mut shows = read_map(&path);
            shows.insert(key, meta);
            save_map(&path, &shows);
            let spath = self.dir.join("seasons.json");
            let mut all = read_map(&spath);
            for (k, sm) in season_metas {
                all.insert(k, sm);
            }
            save_map(&spath, &all);
        }
        let mpath = self.dir.join("matches.json");
        let mut matches = read_map(&mpath);
        let mut m = Value::obj();
        m.push("id", id);
        m.push("at", now);
        m.push("pinned", true);
        matches.insert(folder.to_string(), m);
        save_map(&mpath, &matches);
        Ok(())
    }

    /// What each folder was matched to: (TMDB id, 0 when nothing fitted; set by hand).
    pub fn matches(&self) -> HashMap<String, (i64, bool)> {
        read_map(&self.dir.join("matches.json"))
            .into_iter()
            .map(|(k, v)| {
                let pinned = v.get("pinned").and_then(Value::bool).unwrap_or(false);
                (k, (v.n("id") as i64, pinned))
            })
            .collect()
    }

    /// Episodes TMDB says have aired that aren't in the library, by show item id:
    /// `[(season, [episode…])]`. Specials are left out. Shows whose details predate the
    /// season list are skipped until the next sync.
    pub fn missing(&self, catalog: &Catalog) -> HashMap<String, Vec<(i32, Vec<i32>)>> {
        let matches = self.matches();
        let shows = read_map(&self.dir.join("shows.json"));
        let seasons = read_map(&self.dir.join("seasons.json"));
        let today = civil_date(unix_now());
        let mut out = HashMap::new();
        for &si in &catalog.shows {
            let show = catalog.item(si);
            let Some(&(tid, _)) = matches.get(show.folder()).filter(|m| m.0 > 0) else {
                continue;
            };
            let Some(meta) = shows.get(&tid.to_string()) else {
                continue;
            };
            let Some(list) = meta.get("seasons_tmdb").map(Value::arr) else {
                continue;
            };
            let have: std::collections::HashSet<(i32, i32)> = catalog
                .episodes_of(si)
                .iter()
                .map(|&e| (catalog.item(e).season, catalog.item(e).episode))
                .collect();
            let last = meta.get("last_aired");
            let (ls, le) = last.map_or((0, 0), |l| (l.n("s") as i32, l.n("e") as i32));
            let mut gaps = Vec::new();
            for s in list {
                let n = s.n("n") as i32;
                if n <= 0 {
                    continue;
                }
                let aired: Vec<i32> = match seasons
                    .get(&format!("{tid}/{n}"))
                    .and_then(|sm| sm.get("episodes"))
                    .filter(|e| matches!(e, Value::Obj(_)))
                {
                    Some(Value::Obj(eps)) => eps
                        .iter()
                        .filter(|(_, em)| {
                            let d = em.s("date");
                            !d.is_empty() && d <= today.as_str()
                        })
                        .filter_map(|(k, _)| k.parse().ok())
                        .collect(),
                    _ => {
                        let d = s.s("date");
                        if d.is_empty() || d > today.as_str() || (ls > 0 && n > ls) {
                            continue;
                        }
                        let mut count = s.n("eps") as i32;
                        if n == ls && le > 0 {
                            count = count.min(le);
                        }
                        (1..=count).collect()
                    }
                };
                let mut gone: Vec<i32> = aired
                    .into_iter()
                    .filter(|&e| !have.contains(&(n, e)))
                    .collect();
                gone.sort_unstable();
                gone.dedup();
                if !gone.is_empty() {
                    gaps.push((n, gone));
                }
            }
            if !gaps.is_empty() {
                out.insert(show.id.clone(), gaps);
            }
        }
        out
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

    fn fetch_show(&self, id: i64, now: f64) -> Option<Value> {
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
        let seasons: Vec<Value> = v
            .get("seasons")
            .map(Value::arr)
            .unwrap_or_default()
            .iter()
            .map(|s| {
                let mut o = Value::obj();
                o.push("n", s.n("season_number") as i64);
                o.push("eps", s.n("episode_count") as i64);
                push_nonempty(&mut o, "date", s.s("air_date"));
                o
            })
            .collect();
        if !seasons.is_empty() {
            m.push("seasons_tmdb", Value::Arr(seasons));
        }
        if let Some(l) = v
            .get("last_episode_to_air")
            .filter(|l| matches!(l, Value::Obj(_)))
        {
            let mut o = Value::obj();
            o.push("s", l.n("season_number") as i64);
            o.push("e", l.n("episode_number") as i64);
            m.push("last_aired", o);
        }
        m.push("at", now);
        m.push("v", SHOW_VERSION);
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

fn search_path(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Movie => ("/search/movie", "year"),
        _ => ("/search/tv", "first_air_date_year"),
    }
}

/// A search result's name and date (films and shows name them differently).
fn result_name(r: &Value) -> (&str, &str) {
    if r.get("title").is_some() || r.get("release_date").is_some() {
        (r.s("title"), r.s("release_date"))
    } else {
        (r.s("name"), r.s("first_air_date"))
    }
}

/// Whether two names are the same title: equal once lower-cased and stripped of
/// punctuation, or one holds all the other's words with most of its own.
fn same_title(a: &str, b: &str) -> bool {
    let (a, b) = (norm_title(a), norm_title(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let wa: Vec<&str> = a.split(' ').collect();
    let wb: Vec<&str> = b.split(' ').collect();
    let common = wa.iter().filter(|w| wb.contains(w)).count();
    let (small, big) = (wa.len().min(wb.len()), wa.len().max(wb.len()));
    common == small && common * 3 >= big * 2
}

/// The first of TMDB's top results that is this title, from this year (±1).
fn pick(results: &[Value], title: &str, year: i32) -> Option<i64> {
    results.iter().take(8).find_map(|r| {
        let id = r.n("id") as i64;
        if id <= 0 {
            return None;
        }
        let (name, date) = result_name(r);
        let original = if r.get("original_title").is_some() {
            r.s("original_title")
        } else {
            r.s("original_name")
        };
        // Nothing to judge by: take TMDB's word for it.
        let unnamed = name.is_empty() && original.is_empty();
        let named = unnamed || same_title(name, title) || same_title(original, title);
        let ry = year_of(date).unwrap_or(0) as i32;
        let dated = year == 0 || ry == 0 || (ry - year).abs() <= 1;
        (named && dated).then_some(id)
    })
}

/// Whether a show is still making episodes (worth looking up again now and then).
fn still_airing(meta: &Value) -> bool {
    !matches!(meta.s("status"), "Ended" | "Canceled" | "Cancelled")
}

/// `YYYY-MM-DD` (UTC) for Unix seconds.
fn civil_date(secs: i64) -> String {
    // Howard Hinnant's days-to-civil.
    let z = secs.div_euclid(86400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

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

fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7F)
}

pub(crate) fn fetch_bytes(url: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    if has_control_char(url) || bearer.is_some_and(has_control_char) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "control character in URL or header",
        ));
    }
    if let Some(rest) = url.strip_prefix("http://") {
        fetch_http(rest, bearer)
    } else if url.starts_with("https://") {
        fetch_https_curl(url, bearer)
    } else {
        Err(std::io::Error::other("unsupported URL scheme"))
    }
}

fn fetch_https_curl(url: &str, bearer: Option<&str>) -> std::io::Result<Vec<u8>> {
    if has_control_char(url) || bearer.is_some_and(has_control_char) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "control character in URL or header",
        ));
    }
    // Pass URL and Authorization via stdin (`--config -`) so the API key never appears in `ps`.
    let mut cfg = format!(
        "url = \"{}\"\n",
        url.replace('\\', "\\\\").replace('"', "\\\"")
    );
    if let Some(tok) = bearer {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            tok.replace('\\', "\\\\").replace('"', "\\\"")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(951_782_400), "2000-02-29");
        assert_eq!(civil_date(1_796_428_800), "2026-12-05");
    }

    #[test]
    fn titles_that_are_the_same() {
        assert!(same_title("Dune: Part Two", "Dune Part Two"));
        assert!(same_title("The Office (US)", "The Office US"));
        assert!(same_title("Severance", "severance"));
        assert!(!same_title("Dune", "Dune Part Two"));
        assert!(!same_title("ghost of the", "Ghost"));
        assert!(!same_title("", "x"));
    }

    #[test]
    fn picks_only_a_real_match() {
        let r = |id: i64, title: &str, date: &str| {
            let mut o = Value::obj();
            o.push("id", id);
            o.push("title", title);
            o.push("release_date", date);
            o
        };
        let results = vec![r(1, "Dune", "1984-12-14"), r(2, "Dune", "2021-09-15")];
        assert_eq!(pick(&results, "Dune", 2021), Some(2));
        assert_eq!(pick(&results, "Dune", 0), Some(1));
        assert_eq!(pick(&results, "Dune", 1999), None);
        assert_eq!(pick(&results, "Some Home Video", 0), None);
        let mut bare = Value::obj();
        bare.push("id", 7);
        assert_eq!(pick(&[bare], "Anything", 2020), Some(7));
    }

    #[test]
    fn rejects_control_characters_in_urls_and_tokens() {
        for bad in [
            "https://api.example.com/3/movie/1\noutput = /tmp/x",
            "https://api.example.com/3/movie/1\r\nHost: evil",
            "https://api.example.com/3/movie/\x001",
            "https://api.example.com/3/movie/\x7f1",
            "http://127.0.0.1:1/a\nb",
        ] {
            let err = fetch_bytes(bad, None).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
        }
        let err = fetch_bytes(
            "https://api.example.com/3/movie/1",
            Some("tok\nurl = file:///etc/passwd"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn outage_never_caches_zero_in_matches_json() {
        let dir = std::env::temp_dir().join(format!("tmdb-outage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let state = dir.join("state");
        let film = root.join("Movies/Skyline (2024)/Skyline (2024).mkv");
        std::fs::create_dir_all(film.parent().unwrap()).unwrap();
        std::fs::write(&film, [0u8; 32]).unwrap();
        let cat = Catalog::scan(&root, Some(&state));

        // Server that answers 503 Service Unavailable (transient outage).
        let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let srv = std::thread::spawn(move || {
            ln.set_nonblocking(true).unwrap();
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = ln.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                }
                let _ = write!(
                    s,
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
            }
        });

        let tmdb = Tmdb::new(&state, "made-up-key".into())
            .with_bases(format!("http://{addr}/3"), format!("http://{addr}/img"));
        assert_eq!(tmdb.sync_catalog(&cat), 0);
        assert!(tmdb.take_failures() >= 1);
        assert!(
            tmdb.matches().is_empty(),
            "outage must NOT write id=0 to matches.json"
        );
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
