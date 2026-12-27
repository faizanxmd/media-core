//! TMDB's answers about everything in the library, kept in the database: which title each
//! folder was matched to, and the details of films, shows and seasons by TMDB's id.

use super::describing::{FILM_VERSION, SHOW_VERSION};
use super::Tmdb;
use crate::library::model::json_col;
use crate::library::{fields, Library, LocalTitle, Result, TitleKind};
use crate::unix_now;
use rusqlite::{params, Connection, OptionalExtension};
use shared::json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

/// How often a show still airing has its details and seasons looked up again.
const AIRING_RECHECK: f64 = 3.0 * 86400.0;

/// The fields of a title's details, in the order the apps get them.
const FIELDS: &[&str] = &[
    "tmdb", "title", "year", "overview", "tagline", "poster", "backdrop", "logo", "still",
    "rating", "genres", "cast", "director", "music", "creator", "runtime", "cert", "date",
    "studio", "status", "v",
];

/// TMDB's details as the apps get them.
pub fn tmeta(v: &Value) -> Value {
    fields(v, FIELDS)
}

/// Whether these are a show's details, not a film's: a show's are written as a later version.
pub(in crate::library) fn of_a_show(details: &Value) -> bool {
    details.n("v") as i64 >= SHOW_VERSION
}

/// TMDB's id for a film's or show's folder: 0 when nothing fitted, None before it was looked up.
pub(in crate::library) fn match_in(c: &Connection, folder: &str) -> Result<Option<i64>> {
    let mut st = c.prepare_cached("SELECT tmdb_id FROM tmdb_matches WHERE folder = ?1")?;
    Ok(st.query_row([folder], |r| r.get(0)).optional()?)
}

/// Only what a person chose replaces a match that is there.
pub(in crate::library) fn keep_match_in(
    c: &Connection,
    folder: &str,
    id: i64,
    by_hand: bool,
    at: f64,
) -> Result<()> {
    c.execute(
        "INSERT INTO tmdb_matches (folder, tmdb_id, by_hand, at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (folder) DO UPDATE SET
             tmdb_id = excluded.tmdb_id, by_hand = excluded.by_hand, at = excluded.at
         WHERE excluded.by_hand",
        params![folder, id, by_hand, at],
    )?;
    Ok(())
}

/// TMDB's details of a film or show by its id, or of a season by `<show>/<number>`.
pub(in crate::library) fn details_in(
    c: &Connection,
    kind: TitleKind,
    key: &str,
) -> Result<Option<Value>> {
    let sql = "SELECT details_json FROM tmdb_details WHERE kind = ?1 AND key = ?2";
    let mut st = c.prepare_cached(sql)?;
    let found = st.query_row([kind.as_str(), key], |r| json_col(r, 0));
    Ok(found.optional()?.flatten())
}

pub(in crate::library) fn keep_details_in(
    c: &Connection,
    kind: TitleKind,
    key: &str,
    details: &Value,
) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO tmdb_details (kind, key, details_json) VALUES (?1, ?2, ?3)",
        [kind.as_str(), key, &details.to_json()],
    )?;
    Ok(())
}

impl Library {
    pub(super) fn tmdb_details(&self, kind: TitleKind, key: &str) -> Result<Option<Value>> {
        details_in(&self.lock(), kind, key)
    }

    pub(super) fn keep_tmdb_details(&self, kind: TitleKind, key: &str, v: &Value) -> Result<()> {
        keep_details_in(&self.lock(), kind, key, v)
    }

    /// The TMDB id each folder was matched to (0 when nothing fitted).
    pub fn tmdb_matches(&self) -> Result<HashMap<String, i64>> {
        let c = self.lock();
        let mut st = c.prepare_cached("SELECT folder, tmdb_id FROM tmdb_matches")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The seasons with episodes at TorBox, by their show's TMDB id.
    fn torbox_seasons(&self) -> Result<BTreeMap<i64, Vec<i32>>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT DISTINCT s.tmdb_id, t.season_num FROM storage_locations l
               JOIN files f ON f.id = l.file_id
               JOIN editions e ON e.id = f.edition_id
               JOIN titles t ON t.id = e.title_id
               JOIN titles s ON s.id = t.show_id
             WHERE l.kind = 'torbox_remote' AND l.available = 1
               AND s.tmdb_id > 0 AND t.season_num IS NOT NULL
             ORDER BY 1, 2",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut seasons: BTreeMap<i64, Vec<i32>> = BTreeMap::new();
        for row in rows {
            let (show, season) = row?;
            seasons.entry(show).or_default().push(season);
        }
        Ok(seasons)
    }

    /// Those of them TMDB hasn't told about yet, as `<show>/<number>`.
    pub(crate) fn seasons_to_look_up(&self) -> Result<HashSet<String>> {
        let mut unknown = HashSet::new();
        for (show, seasons) in self.torbox_seasons()? {
            for n in seasons {
                let key = format!("{show}/{n}");
                if self.tmdb_details(TitleKind::Season, &key)?.is_none() {
                    unknown.insert(key);
                }
            }
        }
        Ok(unknown)
    }
}

impl Tmdb {
    /// Looks up what is missing or old for the films and shows in the library folder, until
    /// `busy`. Says how much is new.
    pub(crate) fn sync(&self, busy: &dyn Fn() -> bool) -> Result<usize> {
        let mut new = 0;
        for title in self.library.local_titles()? {
            if busy() {
                break;
            }
            new += self.sync_title(&title, busy)?;
        }
        Ok(new)
    }

    /// The same for the shows with episodes at TorBox. It is a question or two for each season,
    /// so it doesn't wait for whoever is watching.
    pub(crate) fn sync_torbox(&self) -> Result<usize> {
        let now = unix_now() as f64;
        let mut new = 0;
        for (id, seasons) in self.library.torbox_seasons()? {
            new += self.sync_show(id, &seasons, now, &|| false)?;
        }
        Ok(new)
    }

    fn sync_title(&self, title: &LocalTitle, busy: &dyn Fn() -> bool) -> Result<usize> {
        let now = unix_now() as f64;
        let mut new = 0;
        let known = match_in(&self.library.lock(), &title.folder)?;
        let id = match known {
            Some(id) => id,
            None => {
                let Some(id) = self.find(title.kind, &title.title, title.year) else {
                    return Ok(0);
                };
                keep_match_in(&self.library.lock(), &title.folder, id, false, now)?;
                new += 1;
                id
            }
        };
        if id <= 0 {
            return Ok(new);
        }
        if title.kind == TitleKind::Movie {
            let key = id.to_string();
            let known = self.library.tmdb_details(TitleKind::Movie, &key)?;
            if known.is_none_or(|m| (m.n("v") as i64) < FILM_VERSION) {
                new += self.keep(TitleKind::Movie, &key, self.film(id))?;
            }
            return Ok(new);
        }
        Ok(new + self.sync_show(id, &title.seasons(), now, busy)?)
    }

    fn sync_show(
        &self,
        id: i64,
        seasons: &[i32],
        now: f64,
        busy: &dyn Fn() -> bool,
    ) -> Result<usize> {
        let mut new = 0;
        let key = id.to_string();
        let known = self.library.tmdb_details(TitleKind::Show, &key)?;
        let airing = known.as_ref().is_some_and(still_airing);
        let old = |m: &Value| airing && now - m.n("at") > AIRING_RECHECK;
        if known.is_none_or(|m| (m.n("v") as i64) < SHOW_VERSION || old(&m)) {
            new += self.keep(TitleKind::Show, &key, self.show(id, now))?;
        }
        for &n in seasons {
            if busy() {
                break;
            }
            let key = format!("{id}/{n}");
            let known = self.library.tmdb_details(TitleKind::Season, &key)?;
            if known.is_none_or(|m| old(&m)) {
                new += self.keep(TitleKind::Season, &key, self.season(id, n, now))?;
            }
        }
        Ok(new)
    }

    /// Keeps an answer, when there was one. Says how many that is.
    fn keep(&self, kind: TitleKind, key: &str, answer: Option<Value>) -> Result<usize> {
        let Some(details) = answer else { return Ok(0) };
        self.library.keep_tmdb_details(kind, key, &details)?;
        Ok(1)
    }

    /// Matches a folder to the title a person picked, for good.
    pub fn pin(&self, title: &LocalTitle, id: i64) -> std::result::Result<(), String> {
        if id <= 0 {
            return Err("nothing to match".into());
        }
        let now = unix_now() as f64;
        let details = match title.kind {
            TitleKind::Movie => self.film(id),
            _ => self.show(id, now),
        };
        let details = details.ok_or("TMDB didn't answer; try again")?;
        let seasons = title.seasons().into_iter();
        let seasons = seasons.map(|n| (n, self.season(id, n, now)));
        let seasons: Vec<_> = seasons.collect();
        let keep = || -> Result<()> {
            let mut c = self.library.lock();
            let tx = c.transaction()?;
            keep_details_in(&tx, title.kind, &id.to_string(), &details)?;
            for (n, season) in &seasons {
                if let Some(season) = season {
                    keep_details_in(&tx, TitleKind::Season, &format!("{id}/{n}"), season)?;
                }
            }
            keep_match_in(&tx, &title.folder, id, true, now)?;
            Ok(tx.commit()?)
        };
        keep().map_err(|e| e.to_string())
    }

    /// The details of a film or show that isn't in the library folder, by its id or else its
    /// name.
    pub fn meta_for(
        &self,
        kind: TitleKind,
        title: &str,
        year: i32,
        tmdb_id: Option<i64>,
    ) -> Option<Value> {
        let show = kind == TitleKind::Show;
        let find = |title: &str, year| self.find(kind, title, year);
        let id = match tmdb_id.filter(|&id| id > 0) {
            Some(id) => id,
            None => match find(title, year)? {
                0 if title.contains(" Vol ") => find(&title.replace(" Vol ", " Vol. "), year)?,
                // The year in a season's name is often that season's.
                0 if show && year > 0 => find(title, 0)?,
                id => id,
            },
        };
        if id <= 0 {
            return None;
        }
        let key = id.to_string();
        let kept = self.library.tmdb_details(kind, &key);
        let kept = kept.ok().flatten();
        let version = if show { SHOW_VERSION } else { FILM_VERSION };
        if let Some(m) = kept.filter(|m| m.n("v") as i64 >= version) {
            return Some(tmeta(&m));
        }
        let m = match show {
            true => self.show(id, unix_now() as f64)?,
            false => self.film(id)?,
        };
        // Not kept, it is only looked up again.
        let _ = self.library.keep_tmdb_details(kind, &key, &m);
        Some(tmeta(&m))
    }

    /// How many episodes of a show in the library folder TMDB says have aired that aren't
    /// there. Specials are left out.
    pub fn missing(&self, show: &LocalTitle, id: i64) -> Result<usize> {
        let details = |kind, key: &str| self.library.tmdb_details(kind, key);
        let Some(told) = details(TitleKind::Show, &id.to_string())? else {
            return Ok(0);
        };
        let today = civil_date(unix_now());
        let here: HashSet<(i32, i32)> = show.episodes.iter().copied().collect();
        let mut missing = 0;
        for s in told.get("seasons_tmdb").map(Value::arr).unwrap_or_default() {
            let n = s.n("n") as i32;
            if n > 0 {
                let known = details(TitleKind::Season, &format!("{id}/{n}"))?;
                let aired = aired(&told, s, known.as_ref(), &today);
                missing += aired.iter().filter(|&&e| !here.contains(&(n, e))).count();
            }
        }
        Ok(missing)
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
    use crate::library::folder::Folder;
    use crate::library::OldFiles;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(951_782_400), "2000-02-29");
        assert_eq!(civil_date(1_796_428_800), "2026-12-05");
    }

    #[test]
    fn an_outage_says_nothing_about_a_title() {
        let dir = std::env::temp_dir().join(format!("tmdb-outage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let state = dir.join("state");
        let film = root.join("Movies/Skyline (2024)/Skyline (2024).mkv");
        std::fs::create_dir_all(film.parent().unwrap()).unwrap();
        std::fs::write(&film, [0u8; 32]).unwrap();
        let library = Arc::new(Library::open_in_memory().unwrap());
        let folder = Folder::read(&root);
        library.sync_folder(&folder, &OldFiles::default()).unwrap();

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

        let tmdb = Tmdb::new(&state, "made-up-key".into(), library.clone())
            .with_bases(format!("http://{addr}/3"), format!("http://{addr}/img"));
        assert_eq!(tmdb.sync(&|| false).unwrap(), 0);
        assert!(tmdb.take_failures() >= 1);
        assert!(
            library.tmdb_matches().unwrap().is_empty(),
            "an outage must not be kept as \"no such title\""
        );
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
