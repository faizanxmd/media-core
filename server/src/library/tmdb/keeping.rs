//! The details of everything in the library, kept as JSON files: which title each folder was
//! matched to (`matches`), and the details of `movies`, `shows` and `seasons` by TMDB's id.

use super::describing::{FILM_VERSION, SHOW_VERSION};
use super::Tmdb;
use crate::disk::{read_map, save_map};
use crate::library::folder::{tmeta, Catalog, Item, Kind};
use crate::unix_now;
use shared::json::Value;
use std::collections::{HashMap, HashSet};

/// How often a show still airing has its details and seasons looked up again.
const AIRING_RECHECK: f64 = 3.0 * 86400.0;

/// What the files hold, or what is new for them.
#[derive(Default)]
struct Kept {
    /// By the title's folder: TMDB's id, 0 when nothing fitted.
    matches: HashMap<String, Value>,
    movies: HashMap<String, Value>,
    shows: HashMap<String, Value>,
    /// By `<show>/<season>`.
    seasons: HashMap<String, Value>,
}

fn chosen(id: i64, now: f64, by_hand: bool) -> Value {
    let mut m = Value::obj();
    m.push("id", id);
    m.push("at", now);
    if by_hand {
        m.push("pinned", true);
    }
    m
}

impl Tmdb {
    fn read(&self, what: &str) -> HashMap<String, Value> {
        read_map(&self.dir.join(format!("{what}.json")))
    }

    /// Adds `new` to the files. Only what a person chose replaces a match that is there.
    fn keep(&self, new: Kept) {
        let _one_at_a_time = self.changing.lock().unwrap_or_else(|p| p.into_inner());
        for (what, new) in [
            ("movies", new.movies),
            ("shows", new.shows),
            ("seasons", new.seasons),
            ("matches", new.matches),
        ] {
            if new.is_empty() {
                continue;
            }
            let mut all = self.read(what);
            for (key, value) in new {
                if what != "matches" || value.get("pinned").is_some() || !all.contains_key(&key) {
                    all.insert(key, value);
                }
            }
            let _ = save_map(&self.dir.join(format!("{what}.json")), all);
        }
    }

    /// Looks up what is missing or old for the films and shows in `catalog`, until `busy`.
    /// Says how much is new.
    pub(crate) fn sync(&self, catalog: &Catalog, busy: &dyn Fn() -> bool) -> usize {
        let kept = Kept {
            matches: self.read("matches"),
            movies: self.read("movies"),
            shows: self.read("shows"),
            seasons: self.read("seasons"),
        };
        let mut new = Kept::default();
        for &title in catalog.movies.iter().chain(&catalog.shows) {
            if busy() {
                break;
            }
            let title = catalog.item(title);
            if !title.folder().is_empty() {
                self.sync_title(catalog, title, &kept, &mut new, busy);
            }
        }
        let count = new.matches.len() + new.movies.len() + new.shows.len() + new.seasons.len();
        self.keep(new);
        count
    }

    fn sync_title(
        &self,
        catalog: &Catalog,
        title: &Item,
        kept: &Kept,
        new: &mut Kept,
        busy: &dyn Fn() -> bool,
    ) {
        let now = unix_now() as f64;
        let id = match kept.matches.get(title.folder()) {
            Some(m) => m.n("id") as i64,
            None => {
                let Some(id) = self.find(title.kind, &title.title, title.year) else {
                    return;
                };
                let folder = title.folder().to_string();
                new.matches.insert(folder, chosen(id, now, false));
                id
            }
        };
        if id <= 0 {
            return;
        }
        let key = id.to_string();
        if title.kind == Kind::Movie {
            let known = new.movies.get(&key).or(kept.movies.get(&key));
            if known.is_none_or(|m| (m.n("v") as i64) < FILM_VERSION) {
                new.movies.extend(self.film(id).map(|m| (key, m)));
            }
            return;
        }
        let known = new.shows.get(&key).or(kept.shows.get(&key));
        let airing = known.is_some_and(still_airing);
        let old = |m: &Value| airing && now - m.n("at") > AIRING_RECHECK;
        if known.is_none_or(|m| (m.n("v") as i64) < SHOW_VERSION || old(m)) {
            new.shows.extend(self.show(id, now).map(|m| (key, m)));
        }
        for &season in &title.seasons {
            if busy() {
                return;
            }
            let n = catalog.item(season).season;
            let key = format!("{id}/{n}");
            let known = new.seasons.get(&key).or(kept.seasons.get(&key));
            if known.is_none_or(old) {
                let found = self.season(id, n, now);
                new.seasons.extend(found.map(|m| (key, m)));
            }
        }
    }

    /// Matches a folder to the title a person picked, for good.
    pub fn pin(&self, folder: &str, kind: Kind, id: i64, seasons: &[i32]) -> Result<(), String> {
        if folder.is_empty() || id <= 0 {
            return Err("nothing to match".into());
        }
        let now = unix_now() as f64;
        let mut new = Kept::default();
        let (into, found) = match kind {
            Kind::Movie => (&mut new.movies, self.film(id)),
            _ => (&mut new.shows, self.show(id, now)),
        };
        into.insert(
            id.to_string(),
            found.ok_or("TMDB didn't answer; try again")?,
        );
        for &n in seasons {
            let found = self.season(id, n, now);
            new.seasons.extend(found.map(|m| (format!("{id}/{n}"), m)));
        }
        new.matches.insert(folder.into(), chosen(id, now, true));
        self.keep(new);
        Ok(())
    }

    /// The details of a film that isn't in the library folder, by its id or else its name.
    pub fn movie_meta_for(&self, title: &str, year: i32, tmdb_id: Option<i64>) -> Option<Value> {
        let find = |title: &str| self.find(Kind::Movie, title, year);
        let id = match tmdb_id.filter(|&id| id > 0) {
            Some(id) => id,
            None => match find(title)? {
                0 if title.contains(" Vol ") => find(&title.replace(" Vol ", " Vol. "))?,
                id => id,
            },
        };
        if id <= 0 {
            return None;
        }
        let key = id.to_string();
        let kept = self.read("movies").remove(&key);
        if let Some(m) = kept.filter(|m| m.n("v") as i64 >= FILM_VERSION) {
            return Some(tmeta(&m));
        }
        let m = self.film(id)?;
        let details = tmeta(&m);
        let mut new = Kept::default();
        new.movies.insert(key, m);
        self.keep(new);
        Some(details)
    }

    /// The TMDB id each folder was matched to (0 when nothing fitted).
    pub fn matches(&self) -> HashMap<String, i64> {
        let ids = self.read("matches").into_iter();
        ids.map(|(folder, m)| (folder, m.n("id") as i64)).collect()
    }

    /// How many episodes TMDB says have aired that aren't in the library, by show item id.
    /// Specials are left out.
    pub fn missing(&self, catalog: &Catalog) -> HashMap<String, usize> {
        let (matches, shows, seasons) = (self.matches(), self.read("shows"), self.read("seasons"));
        let today = civil_date(unix_now());
        let mut out = HashMap::new();
        for &si in &catalog.shows {
            let show = catalog.item(si);
            let id = matches.get(show.folder()).copied().unwrap_or(0);
            let Some(details) = shows.get(&id.to_string()) else {
                continue;
            };
            let episodes = catalog.episodes_of(si);
            let here: HashSet<(i32, i32)> = episodes
                .iter()
                .map(|&e| (catalog.item(e).season, catalog.item(e).episode))
                .collect();
            let numbered = details.get("seasons_tmdb").map(Value::arr);
            let numbered = numbered.unwrap_or_default().iter();
            let missing: usize = numbered
                .filter(|s| s.n("n") > 0.0)
                .map(|s| {
                    let n = s.n("n") as i32;
                    let known = seasons.get(&format!("{id}/{n}"));
                    let aired = aired(details, s, known, &today);
                    aired.iter().filter(|&&e| !here.contains(&(n, e))).count()
                })
                .sum();
            if missing > 0 {
                out.insert(show.id.clone(), missing);
            }
        }
        out
    }
}

/// The episodes of one season that were on by `today`: by their own dates when the season's
/// details are `known`, else as many as the show's details say.
fn aired(show: &Value, season: &Value, known: Option<&Value>, today: &str) -> HashSet<i32> {
    let by_now = |v: &Value| !v.s("date").is_empty() && v.s("date") <= today;
    if let Some(Value::Obj(episodes)) = known.and_then(|k| k.get("episodes")) {
        let on = episodes.iter().filter(|(_, e)| by_now(e));
        return on.filter_map(|(n, _)| n.parse().ok()).collect();
    }
    let last = show.get("last_aired");
    let (last_season, last_episode) = last.map_or((0, 0), |l| (l.n("s") as i32, l.n("e") as i32));
    let n = season.n("n") as i32;
    if !by_now(season) || (last_season > 0 && n > last_season) {
        return HashSet::new();
    }
    let mut count = season.n("eps") as i32;
    if n == last_season && last_episode > 0 {
        count = count.min(last_episode);
    }
    (1..=count).collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(951_782_400), "2000-02-29");
        assert_eq!(civil_date(1_796_428_800), "2026-12-05");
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
        assert_eq!(tmdb.sync(&cat, &|| false), 0);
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
