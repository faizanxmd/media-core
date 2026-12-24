//! Reading and writing titles, editions, files and where they're stored; promoting a file to
//! the library folder; and the hand-made edition changes (merge, split).
//!
//! The `pub(super)` helpers take a `&Connection` (a `Transaction` derefs to one) so the
//! rest of the library can compose them inside one transaction; the `Library`
//! methods take the lock once and call them.

use super::model::{
    json_text, many, one, Cells, Edition, MediaFile, MergeSuggestion, StorageKind, StorageLocation,
    Stored, Title, TitleKind,
};
use super::{opaque_id, Error, Library, Result};
use crate::library::names::{norm_title, sort_key};
use crate::unix_now;
use rusqlite::{params, Connection, OptionalExtension};
use shared::json::Value;

/// Editions within this much of each other are suggested as one cut: 3% of the longer, but
/// never less than two minutes.
const MERGE_HINT_MIN_MS: i64 = 120_000;
const MERGE_HINT_PERCENT: i64 = 3;

/// A title to create.
#[derive(Clone, Debug, PartialEq)]
pub struct NewTitle {
    pub kind: TitleKind,
    pub title: String,
    pub year: i32,
    pub parent_id: Option<String>,
    pub show_id: Option<String>,
    pub season_num: Option<i32>,
    pub episode_num: Option<i32>,
    pub tmdb_id: Option<i64>,
    pub metadata: Option<Value>,
    /// Unix seconds (0: now).
    pub added_at: i64,
}

impl NewTitle {
    pub fn new(kind: TitleKind, title: &str, year: i32) -> NewTitle {
        NewTitle {
            kind,
            title: title.to_string(),
            year,
            parent_id: None,
            show_id: None,
            season_num: None,
            episode_num: None,
            tmdb_id: None,
            metadata: None,
            added_at: 0,
        }
    }

    /// What the id is made from, so a rebuilt database gives the same titles the same ids.
    fn seed(&self) -> String {
        match self.kind {
            TitleKind::Movie | TitleKind::Show => format!(
                "{}:{}:{}",
                self.kind.as_str(),
                norm_title(&self.title),
                self.year
            ),
            TitleKind::Season => format!(
                "{}:s{}",
                self.parent_id.as_deref().unwrap_or(""),
                self.season_num.unwrap_or(0)
            ),
            TitleKind::Episode => format!(
                "{}:e{}",
                self.parent_id.as_deref().unwrap_or(""),
                self.episode_num.unwrap_or(0)
            ),
        }
    }
}

/// A storage location to record (`upsert_location`); `(file, kind, device)` is its key.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocationUpsert {
    pub local_path: Option<String>,
    pub rel_path: Option<String>,
    pub infohash: Option<String>,
    pub torbox_torrent_id: Option<i64>,
    pub torbox_file_id: Option<i64>,
    pub cache_key: Option<String>,
    pub cached_bytes: Option<i64>,
    pub device_id: String,
    pub available: bool,
}

/// An edition's own timeline, as a file reports it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    pub duration_ms: Option<i64>,
    pub chapters: Option<Value>,
    pub intro: Option<(f64, f64)>,
    pub credits: Option<(f64, f64)>,
}

impl Timeline {
    /// The length and chapters in a file's details (`MInfo`).
    pub(super) fn of(info: Option<&Value>) -> Timeline {
        let chapters = info.and_then(|i| i.get("chapters"));
        let seconds = info.map(|i| i.n("dur")).filter(|&d| d > 0.0);
        Timeline {
            duration_ms: seconds.map(|s| (s * 1000.0).round() as i64),
            chapters: chapters.filter(|c| !c.arr().is_empty()).cloned(),
            ..Timeline::default()
        }
    }
}

/// A TorBox file the library knows: its id here, identity and a name for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudFile {
    pub file_id: String,
    pub identity_key: String,
    pub label: String,
    pub filename: String,
}

/// A cut named in a file name (`Film.2019.Directors.Cut.2160p…`), or "Default".
pub fn edition_label(name: &str) -> String {
    let words = format!(" {} ", norm_title(name));
    const CUTS: &[(&[&str], &str)] = &[
        (
            &[" director s cut ", " directors cut ", " dc "],
            "Director's Cut",
        ),
        (&[" final cut "], "Final Cut"),
        (&[" extended "], "Extended"),
        (&[" theatrical "], "Theatrical"),
        (&[" unrated "], "Unrated"),
        (&[" imax "], "IMAX"),
    ];
    for (marks, label) in CUTS {
        if marks.iter().any(|m| words.contains(m)) {
            return (*label).to_string();
        }
    }
    "Default".to_string()
}

// ---------------------------------------------------------------------------------------
// Reads.

pub(super) fn get_title(c: &Connection, id: &str) -> Result<Option<Title>> {
    one(c, "WHERE id = ?1", [id])
}

pub(super) fn need_title(c: &Connection, id: &str) -> Result<Title> {
    get_title(c, id)?.ok_or_else(|| Error::NotFound(format!("title {id}")))
}

pub(super) fn get_edition(c: &Connection, id: &str) -> Result<Option<Edition>> {
    one(c, "WHERE id = ?1", [id])
}

pub(super) fn need_edition(c: &Connection, id: &str) -> Result<Edition> {
    get_edition(c, id)?.ok_or_else(|| Error::NotFound(format!("edition {id}")))
}

pub(super) fn get_file(c: &Connection, id: &str) -> Result<Option<MediaFile>> {
    one(c, "WHERE id = ?1", [id])
}

pub(super) fn need_file(c: &Connection, id: &str) -> Result<MediaFile> {
    get_file(c, id)?.ok_or_else(|| Error::NotFound(format!("file {id}")))
}

pub(super) fn file_by_identity(c: &Connection, key: &str) -> Result<Option<MediaFile>> {
    one(c, "WHERE identity_key = ?1", [key])
}

/// The file whose library copy is at `rel`.
pub(super) fn file_at_local_rel(c: &Connection, rel: &str) -> Result<Option<String>> {
    let mut st = c.prepare_cached(
        "SELECT file_id FROM storage_locations WHERE kind = 'local_permanent' AND rel_path = ?1",
    )?;
    Ok(st.query_row([rel], |r| r.get(0)).optional()?)
}

pub(super) fn editions_of(c: &Connection, title_id: &str) -> Result<Vec<Edition>> {
    many(
        c,
        "WHERE title_id = ?1 ORDER BY is_default DESC, created_at, rowid",
        [title_id],
    )
}

pub(super) fn files_of(c: &Connection, edition_id: &str) -> Result<Vec<MediaFile>> {
    many(
        c,
        "WHERE edition_id = ?1 ORDER BY added_at, rowid",
        [edition_id],
    )
}

pub(super) fn locations_of(c: &Connection, file_id: &str) -> Result<Vec<StorageLocation>> {
    many(c, "WHERE file_id = ?1 ORDER BY id", [file_id])
}

/// Seasons of a show (specials last) or episodes of a season, in order.
pub(super) fn children_of(c: &Connection, parent_id: &str) -> Result<Vec<Title>> {
    many(
        c,
        "WHERE parent_id = ?1 ORDER BY season_num = 0, season_num, episode_num, sort_key, rowid",
        [parent_id],
    )
}

/// An episode, as far as counting and choosing need it.
#[derive(Clone, Debug)]
pub(super) struct Episode {
    pub id: String,
    pub season_id: Option<String>,
}

impl Stored for Episode {
    const TABLE: &'static str = "titles";
    const COLUMNS: &'static str = "id, parent_id";

    fn read(cells: &mut Cells) -> rusqlite::Result<Self> {
        Ok(Episode {
            id: cells.take()?,
            season_id: cells.take()?,
        })
    }
}

/// The episodes of a show or season in viewing order: the main run, then specials.
pub(super) fn episodes_of(c: &Connection, id: &str) -> Result<Vec<Episode>> {
    many(
        c,
        // "+": found by its show. The index on kind would go through every episode there is.
        "WHERE +kind = 'episode' AND (show_id = ?1 OR parent_id = ?1)
         ORDER BY season_num = 0, season_num, episode_num, sort_key, rowid",
        [id],
    )
}

pub(super) fn titles_of_kind(c: &Connection, kind: TitleKind) -> Result<Vec<Title>> {
    many(
        c,
        "WHERE kind = ?1 ORDER BY sort_key, year, rowid",
        [kind.as_str()],
    )
}

/// The server can play some file of this edition now.
pub(super) fn edition_available(c: &Connection, edition_id: &str) -> Result<bool> {
    let mut st = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM storage_locations l JOIN files f ON f.id = l.file_id \
         WHERE f.edition_id = ?1 AND l.available = 1 \
           AND l.kind IN ('local_permanent', 'torbox_remote'))",
    )?;
    Ok(st.query_row([edition_id], |r| r.get(0))?)
}

/// The server can play this film or episode, or some episode of this show or season, now.
pub(super) fn title_available(c: &Connection, title_id: &str) -> Result<bool> {
    let mut st = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM storage_locations l \
           JOIN files f ON f.id = l.file_id \
           JOIN editions e ON e.id = f.edition_id \
           JOIN titles t ON t.id = e.title_id \
         WHERE (t.id = ?1 OR t.parent_id = ?1 OR t.show_id = ?1) \
           AND l.available = 1 AND l.kind IN ('local_permanent', 'torbox_remote'))",
    )?;
    Ok(st.query_row([title_id], |r| r.get(0))?)
}

/// The best place to play a file from: the library folder, else TorBox. Phone copies and a
/// cache alone can't serve it.
pub(super) fn best_storage(c: &Connection, file_id: &str) -> Result<Option<StorageLocation>> {
    one(
        c,
        "WHERE file_id = ?1 AND available = 1 AND kind IN ('local_permanent', 'torbox_remote')
         ORDER BY kind = 'torbox_remote', id LIMIT 1",
        [file_id],
    )
}

// ---------------------------------------------------------------------------------------
// Writes.

pub(super) fn insert_title(c: &Connection, t: &NewTitle) -> Result<Title> {
    let base = opaque_id("t", &t.seed());
    let mut id = base.clone();
    let mut n = 1;
    while get_title(c, &id)?.is_some() {
        n += 1;
        id = opaque_id("t", &format!("{}#{n}", t.seed()));
    }
    let now = unix_now();
    let added = if t.added_at > 0 { t.added_at } else { now };
    c.execute(
        "INSERT INTO titles (id, kind, title, sort_key, norm_title, year, parent_id, show_id,
             season_num, episode_num, tmdb_id, metadata_json, added_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            id,
            t.kind.as_str(),
            t.title,
            sort_key(&t.title),
            norm_title(&t.title),
            t.year,
            t.parent_id,
            t.show_id,
            t.season_num,
            t.episode_num,
            t.tmdb_id,
            json_text(t.metadata.as_ref()),
            added,
            now,
        ],
    )?;
    need_title(c, &id)
}

/// Sets a title's name and year, and its TMDB id and metadata when given.
pub(super) fn update_title_text(
    c: &Connection,
    id: &str,
    title: &str,
    year: i32,
    tmdb_id: Option<i64>,
    metadata: Option<&Value>,
) -> Result<()> {
    c.execute(
        "UPDATE titles SET title = ?2, sort_key = ?3, norm_title = ?4, year = ?5,
             tmdb_id = COALESCE(?6, tmdb_id),
             metadata_json = COALESCE(?7, metadata_json),
             updated_at = ?8
         WHERE id = ?1 AND (title IS NOT ?2 OR year IS NOT ?5
             OR (?6 IS NOT NULL AND tmdb_id IS NOT ?6)
             OR (?7 IS NOT NULL AND metadata_json IS NOT ?7))",
        params![
            id,
            title,
            sort_key(title),
            norm_title(title),
            year,
            tmdb_id,
            json_text(metadata),
            unix_now(),
        ],
    )?;
    Ok(())
}

/// The film or show a source's title means, if the library has it: by TMDB id, else by
/// name and year (a show whose year one side doesn't know still matches).
pub(super) fn find_title(
    c: &Connection,
    kind: TitleKind,
    title: &str,
    year: i32,
    tmdb_id: Option<i64>,
) -> Result<Option<Title>> {
    if let Some(tmdb) = tmdb_id.filter(|&t| t > 0) {
        let rest = "WHERE kind = ?1 AND tmdb_id = ?2 ORDER BY rowid LIMIT 1";
        if let Some(t) = one(c, rest, params![kind.as_str(), tmdb])? {
            return Ok(Some(t));
        }
    }
    let norm = norm_title(title);
    if norm.is_empty() {
        return Ok(None);
    }
    let loose_year = kind == TitleKind::Show;
    one(
        c,
        "WHERE kind = ?1 AND norm_title = ?2
           AND (year = ?3 OR (?4 AND (year = 0 OR ?3 = 0)))
           AND (?5 IS NULL OR tmdb_id IS NULL OR tmdb_id = ?5)
         ORDER BY year = ?3 DESC, rowid LIMIT 1",
        params![kind.as_str(), norm, year, loose_year, tmdb_id],
    )
}

/// A season of a show, made if it isn't there yet.
pub(super) fn ensure_season(c: &Connection, show: &Title, season: i32) -> Result<Title> {
    let rest = "WHERE kind = 'season' AND parent_id = ?1 AND season_num = ?2";
    if let Some(t) = one(c, rest, params![show.id, season])? {
        return Ok(t);
    }
    let mut nt = NewTitle::new(TitleKind::Season, &season_name(season), 0);
    nt.parent_id = Some(show.id.clone());
    nt.show_id = Some(show.id.clone());
    nt.season_num = Some(season);
    insert_title(c, &nt)
}

/// An episode of a season, made if it isn't there yet.
pub(super) fn ensure_episode(
    c: &Connection,
    season: &Title,
    episode: i32,
    title: &str,
) -> Result<Title> {
    let rest = "WHERE +kind = 'episode' AND parent_id = ?1 AND episode_num = ?2
         ORDER BY rowid LIMIT 1";
    if let Some(t) = one(c, rest, params![season.id, episode])? {
        return Ok(t);
    }
    let mut nt = NewTitle::new(TitleKind::Episode, title, 0);
    nt.parent_id = Some(season.id.clone());
    nt.show_id = season.show_id.clone();
    nt.season_num = season.season_num;
    nt.episode_num = Some(episode);
    insert_title(c, &nt)
}

pub(super) fn season_name(n: i32) -> String {
    if n == 0 {
        "Specials".into()
    } else {
        format!("Season {n}")
    }
}

/// A new edition of a title; the title's first becomes its default.
pub(super) fn insert_edition(
    c: &Connection,
    title_id: &str,
    label: &str,
    seed: &str,
    timeline: &Timeline,
) -> Result<Edition> {
    let mut id = opaque_id("e", &format!("edition:{seed}"));
    let mut n = 1;
    while get_edition(c, &id)?.is_some() {
        n += 1;
        id = opaque_id("e", &format!("edition:{seed}#{n}"));
    }
    let first: bool = c.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM editions WHERE title_id = ?1)",
        [title_id],
        |r| r.get(0),
    )?;
    c.execute(
        "INSERT INTO editions (id, title_id, label, duration_ms, chapters_json, intro_start_s,
             intro_end_s, credits_start_s, credits_end_s, is_default, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id,
            title_id,
            label,
            timeline.duration_ms,
            json_text(timeline.chapters.as_ref()),
            timeline.intro.map(|s| s.0),
            timeline.intro.map(|s| s.1),
            timeline.credits.map(|s| s.0),
            timeline.credits.map(|s| s.1),
            first,
            unix_now(),
        ],
    )?;
    need_edition(c, &id)
}

/// Writes what a file says about its edition's timeline: all of it when the edition is this
/// one file, else only what the edition doesn't know yet.
pub(super) fn update_timeline(
    c: &Connection,
    edition_id: &str,
    timeline: &Timeline,
    only_file: bool,
) -> Result<()> {
    let sql = if only_file {
        "UPDATE editions SET
             duration_ms = COALESCE(?2, duration_ms),
             chapters_json = COALESCE(?3, chapters_json),
             intro_start_s = ?4, intro_end_s = ?5,
             credits_start_s = ?6, credits_end_s = ?7
         WHERE id = ?1 AND (duration_ms, chapters_json, intro_start_s, intro_end_s,
                 credits_start_s, credits_end_s)
             IS NOT (COALESCE(?2, duration_ms), COALESCE(?3, chapters_json), ?4, ?5, ?6, ?7)"
    } else {
        "UPDATE editions SET
             duration_ms = COALESCE(duration_ms, ?2),
             chapters_json = COALESCE(chapters_json, ?3),
             intro_start_s = COALESCE(intro_start_s, ?4),
             intro_end_s = COALESCE(intro_end_s, ?5),
             credits_start_s = COALESCE(credits_start_s, ?6),
             credits_end_s = COALESCE(credits_end_s, ?7)
         WHERE id = ?1"
    };
    c.execute(
        sql,
        params![
            edition_id,
            timeline.duration_ms,
            json_text(timeline.chapters.as_ref()),
            timeline.intro.map(|s| s.0),
            timeline.intro.map(|s| s.1),
            timeline.credits.map(|s| s.0),
            timeline.credits.map(|s| s.1),
        ],
    )?;
    Ok(())
}

/// A file to record.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileFacts {
    pub filename: String,
    pub size_bytes: i64,
    pub duration_ms: Option<i64>,
    pub mediainfo: Option<Value>,
    pub manifest: Option<Value>,
    /// Unix seconds (0: now).
    pub added_at: i64,
}

pub(super) fn insert_file(
    c: &Connection,
    edition_id: &str,
    identity_key: &str,
    facts: &FileFacts,
) -> Result<MediaFile> {
    let id = opaque_id("f", identity_key);
    let added = if facts.added_at > 0 {
        facts.added_at
    } else {
        unix_now()
    };
    c.execute(
        "INSERT INTO files (id, edition_id, identity_key, filename, size_bytes, duration_ms,
             mediainfo_json, manifest_json, thumb_count, added_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
        params![
            id,
            edition_id,
            identity_key,
            facts.filename,
            facts.size_bytes,
            facts.duration_ms,
            json_text(facts.mediainfo.as_ref()),
            json_text(facts.manifest.as_ref()),
            added,
        ],
    )?;
    need_file(c, &id)
}

/// Refreshes what is known about a file (never its identity, edition or thumbnails). What was
/// read out of a copy on this disk (`info_version`) goes before what TorBox's says.
pub(super) fn update_file_facts(c: &Connection, file_id: &str, facts: &FileFacts) -> Result<()> {
    c.execute(
        "UPDATE files SET filename = ?2, size_bytes = ?3,
             duration_ms = CASE info_version WHEN 0 THEN COALESCE(?4, duration_ms)
                 ELSE duration_ms END,
             mediainfo_json = CASE info_version WHEN 0 THEN COALESCE(?5, mediainfo_json)
                 ELSE mediainfo_json END,
             manifest_json = COALESCE(?6, manifest_json)
         WHERE id = ?1 AND (filename IS NOT ?2 OR size_bytes IS NOT ?3
             OR (info_version = 0 AND (duration_ms IS NOT COALESCE(?4, duration_ms)
                 OR mediainfo_json IS NOT COALESCE(?5, mediainfo_json)))
             OR manifest_json IS NOT COALESCE(?6, manifest_json))",
        params![
            file_id,
            facts.filename,
            facts.size_bytes,
            facts.duration_ms,
            json_text(facts.mediainfo.as_ref()),
            json_text(facts.manifest.as_ref()),
        ],
    )?;
    Ok(())
}

pub(super) fn upsert_location(
    c: &Connection,
    file_id: &str,
    kind: StorageKind,
    l: &LocationUpsert,
) -> Result<()> {
    c.execute(
        "INSERT INTO storage_locations (file_id, kind, local_path, rel_path, infohash,
             torbox_torrent_id, torbox_file_id, cache_key, cached_bytes, device_id, available,
             updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (file_id, kind, device_id) DO UPDATE SET
             local_path = excluded.local_path,
             rel_path = excluded.rel_path,
             infohash = excluded.infohash,
             torbox_torrent_id = excluded.torbox_torrent_id,
             torbox_file_id = excluded.torbox_file_id,
             cache_key = excluded.cache_key,
             cached_bytes = excluded.cached_bytes,
             available = excluded.available,
             updated_at = excluded.updated_at
         -- One that is listed but not ready says so each time: `at_torbox_since` asks when.
         WHERE excluded.available = 0 OR (local_path, rel_path, infohash, torbox_torrent_id, torbox_file_id, cache_key,
                 cached_bytes, available)
             IS NOT (excluded.local_path, excluded.rel_path, excluded.infohash,
                 excluded.torbox_torrent_id, excluded.torbox_file_id, excluded.cache_key,
                 excluded.cached_bytes, excluded.available)",
        params![
            file_id,
            kind.as_str(),
            l.local_path,
            l.rel_path,
            l.infohash,
            l.torbox_torrent_id,
            l.torbox_file_id,
            l.cache_key,
            l.cached_bytes,
            l.device_id,
            l.available,
            unix_now(),
        ],
    )?;
    Ok(())
}

/// Points an id the apps know at a title (and file). An id once given keeps meaning the same thing:
/// only its edition (after a merge or split) and path are refreshed.
pub(super) fn set_alias(
    c: &Connection,
    app_id: &str,
    title_id: &str,
    file: Option<(&str, &str)>,
    kind: &str,
    rel_path: Option<&str>,
) -> Result<()> {
    c.execute(
        "INSERT INTO v1_aliases (v1_id, title_id, edition_id, file_id, kind, rel_path)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (v1_id) DO UPDATE SET
             title_id = excluded.title_id,
             edition_id = excluded.edition_id,
             file_id = excluded.file_id,
             rel_path = COALESCE(excluded.rel_path, rel_path)
         WHERE (title_id, edition_id, file_id, rel_path) IS NOT (excluded.title_id,
             excluded.edition_id, excluded.file_id, COALESCE(excluded.rel_path, rel_path))",
        params![
            app_id,
            title_id,
            file.map(|f| f.1),
            file.map(|f| f.0),
            kind,
            rel_path
        ],
    )?;
    Ok(())
}

/// Saving every alias of a file pointing at the file's edition and that edition's title.
fn realign_aliases(c: &Connection, file_id: &str) -> Result<()> {
    c.execute(
        "UPDATE v1_aliases SET
             edition_id = (SELECT edition_id FROM files WHERE id = ?1),
             title_id = (SELECT e.title_id FROM files f JOIN editions e ON e.id = f.edition_id
                         WHERE f.id = ?1)
         WHERE file_id = ?1",
        [file_id],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Editions by hand.

/// The duration an edition runs for: its own, else its longest file's.
fn edition_duration(c: &Connection, e: &Edition) -> Result<Option<i64>> {
    if let Some(d) = e.duration_ms.filter(|&d| d > 0) {
        return Ok(Some(d));
    }
    Ok(c.query_row(
        "SELECT MAX(duration_ms) FROM files WHERE edition_id = ?1 AND duration_ms > 0",
        [&e.id],
        |r| r.get(0),
    )?)
}

pub(super) fn merge_suggestions(c: &Connection, title_id: &str) -> Result<Vec<MergeSuggestion>> {
    let eds = editions_of(c, title_id)?;
    let mut timed = Vec::new();
    for e in eds {
        if let Some(d) = edition_duration(c, &e)? {
            timed.push((e, d));
        }
    }
    let mut out = Vec::new();
    for (i, (a, da)) in timed.iter().enumerate() {
        for (b, db) in &timed[i + 1..] {
            let longer = (*da).max(*db);
            let allowed = MERGE_HINT_MIN_MS.max(longer * MERGE_HINT_PERCENT / 100);
            if (da - db).abs() <= allowed {
                out.push(MergeSuggestion {
                    title_id: title_id.to_string(),
                    keep_edition_id: a.id.clone(),
                    absorb_edition_id: b.id.clone(),
                    keep_label: a.label.clone(),
                    absorb_label: b.label.clone(),
                    keep_duration_ms: *da,
                    absorb_duration_ms: *db,
                });
            }
        }
    }
    Ok(out)
}

impl Library {
    pub fn get_title(&self, id: &str) -> Result<Option<Title>> {
        get_title(&*self.read()?, id)
    }

    pub fn get_edition(&self, id: &str) -> Result<Option<Edition>> {
        get_edition(&*self.read()?, id)
    }

    pub fn get_file(&self, id: &str) -> Result<Option<MediaFile>> {
        get_file(&*self.read()?, id)
    }

    pub fn file_by_identity(&self, identity_key: &str) -> Result<Option<MediaFile>> {
        file_by_identity(&*self.read()?, identity_key)
    }

    /// A title's editions, the default first.
    pub fn editions(&self, title_id: &str) -> Result<Vec<Edition>> {
        editions_of(&*self.read()?, title_id)
    }

    pub fn files(&self, edition_id: &str) -> Result<Vec<MediaFile>> {
        files_of(&*self.read()?, edition_id)
    }

    pub fn locations(&self, file_id: &str) -> Result<Vec<StorageLocation>> {
        locations_of(&*self.read()?, file_id)
    }

    /// A show's seasons or a season's episodes, in order.
    pub fn children(&self, title_id: &str) -> Result<Vec<Title>> {
        children_of(&*self.read()?, title_id)
    }

    /// Every title of a kind, by sort key.
    pub fn titles(&self, kind: TitleKind) -> Result<Vec<Title>> {
        titles_of_kind(&*self.read()?, kind)
    }

    /// The file a TorBox `(torrent id, file id)` currently holds.
    pub fn cloud_file(&self, torrent_id: u64, file_id: u64) -> Result<Option<CloudFile>> {
        let c = self.lock();
        let id: Option<String> = c
            .query_row(
                "SELECT file_id FROM storage_locations
                 WHERE kind = 'torbox_remote' AND torbox_torrent_id = ?1 AND torbox_file_id = ?2
                 ORDER BY available DESC LIMIT 1",
                params![torrent_id as i64, file_id as i64],
                |r| r.get(0),
            )
            .optional()?;
        let Some(f) = id.and_then(|id| get_file(&c, &id).ok().flatten()) else {
            return Ok(None);
        };
        let title: Option<Title> = c
            .query_row(
                "SELECT title_id FROM editions WHERE id = ?1",
                [&f.edition_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|t| need_title(&c, &t).ok());
        let label = match &title {
            Some(t) => match (t.kind, &t.show_id) {
                (TitleKind::Episode, Some(show)) => {
                    let show = need_title(&c, show).map(|s| s.title).unwrap_or_default();
                    format!(
                        "{show} S{:02}E{:02}",
                        t.season_num.unwrap_or(0),
                        t.episode_num.unwrap_or(0)
                    )
                }
                _ => t.title.clone(),
            },
            None => f.filename.clone(),
        };
        Ok(Some(CloudFile {
            file_id: f.id,
            identity_key: f.identity_key,
            label,
            filename: f.filename,
        }))
    }

    pub fn upsert_location(
        &self,
        file_id: &str,
        kind: StorageKind,
        loc: &LocationUpsert,
    ) -> Result<()> {
        let c = self.lock();
        need_file(&c, file_id)?;
        upsert_location(&c, file_id, kind, loc)
    }

    /// Makes an edition the one its title shows and plays by default.
    pub fn set_default_edition(&self, edition_id: &str) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let e = need_edition(&tx, edition_id)?;
        tx.execute(
            "UPDATE editions SET is_default = (id = ?2) WHERE title_id = ?1",
            params![e.title_id, e.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records the server's sparse cache of a (TorBox) file. Not for one that is gone from
    /// TorBox: the part that was fetched can't be played without the rest.
    pub fn upsert_sparse_cache(
        &self,
        file_id: &str,
        cache_key: &str,
        cached_bytes: i64,
    ) -> Result<()> {
        let c = self.lock();
        need_file(&c, file_id)?;
        let at_torbox: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM storage_locations
             WHERE file_id = ?1 AND kind = 'torbox_remote' AND available = 1)",
            [file_id],
            |r| r.get(0),
        )?;
        if !at_torbox {
            return Ok(());
        }
        let loc = LocationUpsert {
            cache_key: Some(cache_key.to_string()),
            cached_bytes: Some(cached_bytes.max(0)),
            available: true,
            ..LocationUpsert::default()
        };
        upsert_location(&c, file_id, StorageKind::ManagedSparseCache, &loc)
    }

    pub fn remove_sparse_cache(&self, file_id: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM storage_locations WHERE file_id = ?1 AND kind = 'managed_sparse_cache'",
            [file_id],
        )?;
        Ok(())
    }

    /// A file now also lives in the library folder (downloaded from TorBox, say): it gains a
    /// `LocalPermanent` location and the id of its path, and stays the same file in the
    /// same edition, so watch progress and thumbnails carry over. A different file that held
    /// that path gives it up.
    pub fn promote_file_to_local_permanent(
        &self,
        file_id: &str,
        local_path: &str,
        rel_path: &str,
    ) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let f = need_file(&tx, file_id)?;
        let e = need_edition(&tx, &f.edition_id)?;
        let t = need_title(&tx, &e.title_id)?;
        tx.execute(
            "DELETE FROM storage_locations
             WHERE kind = 'local_permanent' AND rel_path = ?1 AND file_id <> ?2",
            params![rel_path, file_id],
        )?;
        let loc = LocationUpsert {
            local_path: Some(local_path.to_string()),
            rel_path: Some(rel_path.to_string()),
            available: true,
            ..LocationUpsert::default()
        };
        upsert_location(&tx, file_id, StorageKind::LocalPermanent, &loc)?;
        let alias = crate::library::folder::path_id(rel_path);
        set_alias(
            &tx,
            &alias,
            &t.id,
            Some((&f.id, &e.id)),
            t.kind.as_str(),
            Some(rel_path),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Folds one edition into another of the same title, by hand: its files, ids and every
    /// profile's progress move over (the more recent progress wins, plays add up), then it
    /// is deleted. One transaction.
    pub fn merge_editions(&self, keep_edition_id: &str, absorb_edition_id: &str) -> Result<()> {
        if keep_edition_id == absorb_edition_id {
            return Err(Error::Invalid(
                "an edition can't be merged into itself".into(),
            ));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        let keep = need_edition(&tx, keep_edition_id)?;
        let absorb = need_edition(&tx, absorb_edition_id)?;
        if keep.title_id != absorb.title_id {
            return Err(Error::Invalid(
                "only editions of the same title can be merged".into(),
            ));
        }
        tx.execute(
            "UPDATE files SET edition_id = ?1 WHERE edition_id = ?2",
            params![keep.id, absorb.id],
        )?;
        tx.execute(
            "UPDATE v1_aliases SET edition_id = ?1 WHERE edition_id = ?2",
            params![keep.id, absorb.id],
        )?;
        super::progress::merge_watch(&tx, &keep.id, &absorb.id)?;
        // What the kept edition doesn't know, it learns from the other.
        let timeline = Timeline {
            duration_ms: absorb.duration_ms,
            chapters: absorb.chapters.clone(),
            intro: absorb.intro,
            credits: absorb.credits,
        };
        update_timeline(&tx, &keep.id, &timeline, false)?;
        if absorb.is_default {
            tx.execute(
                "UPDATE editions SET is_default = 1 WHERE id = ?1",
                [&keep.id],
            )?;
        }
        tx.execute("DELETE FROM editions WHERE id = ?1", [&absorb.id])?;
        tx.commit()?;
        Ok(())
    }

    /// Moves one file out of its edition into a new edition of the same title, by hand (it's
    /// a different cut). Part-way progress last made on that file moves with it; finished
    /// and play counts stay with the old edition too, so nothing is lost.
    pub fn split_file_to_new_edition(&self, file_id: &str, label: &str) -> Result<Edition> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let f = need_file(&tx, file_id)?;
        let old = need_edition(&tx, &f.edition_id)?;
        let siblings: i64 = tx.query_row(
            "SELECT COUNT(*) FROM files WHERE edition_id = ?1",
            [&old.id],
            |r| r.get(0),
        )?;
        if siblings < 2 {
            return Err(Error::Invalid(
                "the file is already its edition's only file".into(),
            ));
        }
        let timeline = Timeline {
            duration_ms: f.duration_ms,
            ..Timeline::default()
        };
        let seed = format!("{}:split:{}", f.identity_key, super::now_f64());
        let new = insert_edition(&tx, &old.title_id, label, &seed, &timeline)?;
        tx.execute(
            "UPDATE files SET edition_id = ?1 WHERE id = ?2",
            params![new.id, f.id],
        )?;
        realign_aliases(&tx, &f.id)?;
        super::progress::split_watch(&tx, &old.id, &new.id, &f.id)?;
        tx.commit()?;
        Ok(new)
    }

    /// Removes TorBox-only files for a deleted torrent (and any unwatched empty editions/titles)
    /// so deleting from TorBox doesn't leave dead `Unavailable` ghosts behind. Returns the
    /// `(file_id, identity_key)` pairs of removed files so disk cache and scrub thumbs can be
    /// purged immediately.
    pub fn prune_torbox_torrent(&self, torrent_id: u64) -> Result<Vec<(String, String)>> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let file_ids: Vec<(String, String, String)> = {
            let mut st = tx.prepare(
                "SELECT DISTINCT f.id, f.edition_id, f.identity_key
                 FROM files f
                 JOIN storage_locations l ON l.file_id = f.id
                 WHERE l.kind = 'torbox_remote' AND l.torbox_torrent_id = ?1",
            )?;
            let rows = st
                .query_map([torrent_id as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            rows
        };
        let mut removed = Vec::new();
        for (fid, eid, identity) in file_ids {
            tx.execute(
                "DELETE FROM storage_locations WHERE file_id = ?1 AND kind = 'torbox_remote' AND torbox_torrent_id = ?2",
                params![fid, torrent_id as i64],
            )?;
            // The part of it that was fetched is no copy: the rest is gone.
            tx.execute(
                "DELETE FROM storage_locations
                 WHERE file_id = ?1 AND kind = 'managed_sparse_cache' AND NOT EXISTS (
                     SELECT 1 FROM storage_locations
                     WHERE file_id = ?1 AND kind = 'torbox_remote' AND available = 1)",
                [&fid],
            )?;
            let other_avail: i64 = tx.query_row(
                "SELECT COUNT(*) FROM storage_locations WHERE file_id = ?1 AND available = 1",
                [&fid],
                |r| r.get(0),
            )?;
            if other_avail == 0 {
                let tid: Option<String> = tx
                    .query_row("SELECT title_id FROM editions WHERE id = ?1", [&eid], |r| {
                        r.get(0)
                    })
                    .ok();
                tx.execute("DELETE FROM files WHERE id = ?1", [&fid])?;
                removed.push((fid, identity));
                let rem_files: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM files WHERE edition_id = ?1",
                    [&eid],
                    |r| r.get(0),
                )?;
                let has_watch: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM watch_state WHERE edition_id = ?1",
                    [&eid],
                    |r| r.get(0),
                )?;
                if rem_files == 0 && has_watch == 0 {
                    tx.execute("DELETE FROM editions WHERE id = ?1", [&eid])?;
                }
                if let Some(tid) = tid {
                    let rem_ed: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM editions WHERE title_id = ?1",
                        [&tid],
                        |r| r.get(0),
                    )?;
                    let rem_children: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM titles WHERE parent_id = ?1 OR show_id = ?1",
                        [&tid],
                        |r| r.get(0),
                    )?;
                    if rem_ed == 0 && rem_children == 0 {
                        tx.execute("DELETE FROM titles WHERE id = ?1", [&tid])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// The films of a torrent in the library: file id and identity.
    pub fn torbox_files(&self, torrent_id: u64) -> Result<Vec<(String, String)>> {
        let c = self.lock();
        let mut st = c.prepare(
            "SELECT DISTINCT f.id, f.identity_key FROM files f
             JOIN storage_locations l ON l.file_id = f.id
             WHERE l.kind = 'torbox_remote' AND l.torbox_torrent_id = ?1",
        )?;
        let rows = st.query_map([torrent_id as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The identities of all files that are at TorBox, or were at some time after `since`.
    pub fn at_torbox_since(&self, since: i64) -> Result<Vec<String>> {
        let c = self.lock();
        let mut st = c.prepare(
            "SELECT DISTINCT f.identity_key FROM files f
             JOIN storage_locations l ON l.file_id = f.id
             WHERE l.kind = 'torbox_remote' AND (l.available = 1 OR l.updated_at > ?1)",
        )?;
        let rows = st.query_map([since], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Takes a title that can't be played any more off the manager's list. Where people are in
    /// it stays, for when it is added again; a title nobody watched goes for good.
    pub fn forget_title(&self, title_id: &str) -> Result<bool> {
        const ITS: &str = "SELECT id FROM titles WHERE ?1 IN (id, parent_id, show_id)";
        let mut c = self.lock();
        let tx = c.transaction()?;
        let watched: bool = tx.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM watch_state WHERE title_id IN ({ITS}))"),
            [title_id],
            |r| r.get(0),
        )?;
        let n = if watched {
            // An edition without files is what a new release takes over, progress and all.
            tx.execute(
                &format!(
                    "DELETE FROM files WHERE edition_id IN
                         (SELECT id FROM editions WHERE title_id IN ({ITS}))
                     AND NOT EXISTS (SELECT 1 FROM storage_locations l
                         WHERE l.file_id = files.id AND l.available = 1
                           AND l.kind IN ('local_permanent', 'torbox_remote'))"
                ),
                [title_id],
            )?;
            tx.execute("UPDATE titles SET forgotten = 1 WHERE id = ?1", [title_id])?
        } else {
            tx.execute("DELETE FROM titles WHERE id = ?1", [title_id])?
        };
        tx.commit()?;
        Ok(n > 0)
    }
}
