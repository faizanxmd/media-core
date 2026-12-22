//! Reading and writing titles, editions, files and where they're stored; promoting a file to
//! the library folder; and the hand-made edition changes (merge, split).
//!
//! The `pub(super)` helpers take a `&Connection` (a `Transaction` derefs to one) so the
//! importers and the watch store can compose them inside one transaction; the `Library`
//! methods take the lock once and call them.

use super::model::{
    json_text, Edition, MediaFile, MergeSuggestion, StorageChoice, StorageKind, StorageLocation,
    Title, TitleKind,
};
use super::{now_secs, opaque_id, Error, Library, Result};
use crate::json::Value;
use crate::library::names::{norm_title, sort_key};
use rusqlite::{params, Connection, OptionalExtension};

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
    let mut st = c.prepare_cached(
        "SELECT id, kind, title, sort_key, year, parent_id, show_id, season_num, episode_num, \
         tmdb_id, metadata_json, added_at, updated_at FROM titles WHERE id = ?1",
    )?;
    Ok(st.query_row([id], Title::from_row).optional()?)
}

pub(super) fn need_title(c: &Connection, id: &str) -> Result<Title> {
    get_title(c, id)?.ok_or_else(|| Error::NotFound(format!("title {id}")))
}

pub(super) fn get_edition(c: &Connection, id: &str) -> Result<Option<Edition>> {
    let mut st = c.prepare_cached(
        "SELECT id, title_id, label, duration_ms, chapters_json, intro_start_s, intro_end_s, \
         credits_start_s, credits_end_s, is_default, created_at FROM editions WHERE id = ?1",
    )?;
    Ok(st.query_row([id], Edition::from_row).optional()?)
}

pub(super) fn need_edition(c: &Connection, id: &str) -> Result<Edition> {
    get_edition(c, id)?.ok_or_else(|| Error::NotFound(format!("edition {id}")))
}

pub(super) fn get_file(c: &Connection, id: &str) -> Result<Option<MediaFile>> {
    let mut st = c.prepare_cached(
        "SELECT id, edition_id, identity_key, filename, size_bytes, duration_ms, mediainfo_json, \
         manifest_json, thumb_count, added_at FROM files WHERE id = ?1",
    )?;
    Ok(st.query_row([id], MediaFile::from_row).optional()?)
}

pub(super) fn need_file(c: &Connection, id: &str) -> Result<MediaFile> {
    get_file(c, id)?.ok_or_else(|| Error::NotFound(format!("file {id}")))
}

pub(super) fn file_by_identity(c: &Connection, key: &str) -> Result<Option<MediaFile>> {
    let mut st = c.prepare_cached(
        "SELECT id, edition_id, identity_key, filename, size_bytes, duration_ms, mediainfo_json, \
         manifest_json, thumb_count, added_at FROM files WHERE identity_key = ?1",
    )?;
    Ok(st.query_row([key], MediaFile::from_row).optional()?)
}

/// The file whose library copy is at `rel`.
pub(super) fn file_at_local_rel(c: &Connection, rel: &str) -> Result<Option<String>> {
    let mut st = c.prepare_cached(
        "SELECT file_id FROM storage_locations WHERE kind = 'local_permanent' AND rel_path = ?1",
    )?;
    Ok(st.query_row([rel], |r| r.get(0)).optional()?)
}

pub(super) fn editions_of(c: &Connection, title_id: &str) -> Result<Vec<Edition>> {
    let mut st = c.prepare_cached(
        "SELECT id, title_id, label, duration_ms, chapters_json, intro_start_s, intro_end_s, \
         credits_start_s, credits_end_s, is_default, created_at FROM editions \
         WHERE title_id = ?1 ORDER BY is_default DESC, created_at, rowid",
    )?;
    let rows = st.query_map([title_id], Edition::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn files_of(c: &Connection, edition_id: &str) -> Result<Vec<MediaFile>> {
    let mut st = c.prepare_cached(
        "SELECT id, edition_id, identity_key, filename, size_bytes, duration_ms, mediainfo_json, \
         manifest_json, thumb_count, added_at FROM files WHERE edition_id = ?1 \
         ORDER BY added_at, rowid",
    )?;
    let rows = st.query_map([edition_id], MediaFile::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn locations_of(c: &Connection, file_id: &str) -> Result<Vec<StorageLocation>> {
    let mut st = c.prepare_cached(
        "SELECT id, file_id, kind, local_path, rel_path, infohash, torbox_torrent_id, \
         torbox_file_id, cache_key, cached_bytes, device_id, available, updated_at \
         FROM storage_locations WHERE file_id = ?1 ORDER BY id",
    )?;
    let rows = st.query_map([file_id], StorageLocation::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Seasons of a show (specials last) or episodes of a season, in order.
pub(super) fn children_of(c: &Connection, parent_id: &str) -> Result<Vec<Title>> {
    let mut st = c.prepare_cached(
        "SELECT id, kind, title, sort_key, year, parent_id, show_id, season_num, episode_num, \
         tmdb_id, metadata_json, added_at, updated_at FROM titles WHERE parent_id = ?1 \
         ORDER BY season_num = 0, season_num, episode_num, sort_key, rowid",
    )?;
    let rows = st.query_map([parent_id], Title::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A show's episodes in viewing order: the main run, then specials.
pub(super) fn episodes_of_show(c: &Connection, show_id: &str) -> Result<Vec<Title>> {
    let mut st = c.prepare_cached(
        "SELECT id, kind, title, sort_key, year, parent_id, show_id, season_num, episode_num, \
         tmdb_id, metadata_json, added_at, updated_at FROM titles \
         WHERE show_id = ?1 AND kind = 'episode' \
         ORDER BY season_num = 0, season_num, episode_num, sort_key, rowid",
    )?;
    let rows = st.query_map([show_id], Title::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn titles_of_kind(c: &Connection, kind: TitleKind) -> Result<Vec<Title>> {
    let mut st = c.prepare_cached(
        "SELECT id, kind, title, sort_key, year, parent_id, show_id, season_num, episode_num, \
         tmdb_id, metadata_json, added_at, updated_at FROM titles WHERE kind = ?1 \
         ORDER BY sort_key, year, rowid",
    )?;
    let rows = st.query_map([kind.as_str()], Title::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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

/// The best place to play a file from: the library folder, else TorBox (with the sparse
/// cache in front when there is one). Phone copies and a cache alone can't serve it.
pub(super) fn best_storage(c: &Connection, file_id: &str) -> Result<Option<StorageChoice>> {
    let locs: Vec<StorageLocation> = locations_of(c, file_id)?
        .into_iter()
        .filter(|l| l.available)
        .collect();
    let find = |k: StorageKind| locs.iter().find(|l| l.kind == k).cloned();
    if let Some(local) = find(StorageKind::LocalPermanent) {
        return Ok(Some(StorageChoice {
            primary: local,
            cache: None,
        }));
    }
    Ok(find(StorageKind::TorBoxRemote).map(|remote| StorageChoice {
        primary: remote,
        cache: find(StorageKind::ManagedSparseCache),
    }))
}

/// The file to play for an edition: the first with a whole copy the server can read, local
/// copies first.
pub(super) fn best_file_of_edition(
    c: &Connection,
    edition_id: &str,
) -> Result<Option<(MediaFile, StorageChoice)>> {
    let mut best: Option<(MediaFile, StorageChoice)> = None;
    for f in files_of(c, edition_id)? {
        if let Some(choice) = best_storage(c, &f.id)? {
            let local = choice.primary.kind == StorageKind::LocalPermanent;
            let had_local = best
                .as_ref()
                .is_some_and(|(_, b)| b.primary.kind == StorageKind::LocalPermanent);
            if best.is_none() || (local && !had_local) {
                best = Some((f, choice));
            }
        }
    }
    Ok(best)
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
    let now = now_secs();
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
            now_secs(),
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
        let sql = format!(
            "SELECT {} FROM titles WHERE kind = ?1 AND tmdb_id = ?2 ORDER BY rowid LIMIT 1",
            Title::COLS
        );
        if let Some(t) = c
            .query_row(&sql, params![kind.as_str(), tmdb], Title::from_row)
            .optional()?
        {
            return Ok(Some(t));
        }
    }
    let norm = norm_title(title);
    if norm.is_empty() {
        return Ok(None);
    }
    let loose_year = kind == TitleKind::Show;
    let sql = format!(
        "SELECT {} FROM titles WHERE kind = ?1 AND norm_title = ?2
           AND (year = ?3 OR (?4 AND (year = 0 OR ?3 = 0)))
           AND (?5 IS NULL OR tmdb_id IS NULL OR tmdb_id = ?5)
         ORDER BY year = ?3 DESC, rowid LIMIT 1",
        Title::COLS
    );
    Ok(c.query_row(
        &sql,
        params![kind.as_str(), norm, year, loose_year, tmdb_id],
        Title::from_row,
    )
    .optional()?)
}

/// A season of a show, made if it isn't there yet.
pub(super) fn ensure_season(c: &Connection, show: &Title, season: i32) -> Result<Title> {
    let sql = format!(
        "SELECT {} FROM titles WHERE kind = 'season' AND parent_id = ?1 AND season_num = ?2",
        Title::COLS
    );
    if let Some(t) = c
        .query_row(&sql, params![show.id, season], Title::from_row)
        .optional()?
    {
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
    let sql = format!(
        "SELECT {} FROM titles WHERE kind = 'episode' AND parent_id = ?1 AND episode_num = ?2
         ORDER BY rowid LIMIT 1",
        Title::COLS
    );
    if let Some(t) = c
        .query_row(&sql, params![season.id, episode], Title::from_row)
        .optional()?
    {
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
            now_secs(),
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
         WHERE id = ?1"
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
        now_secs()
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

/// Refreshes what is known about a file (never its identity, edition or thumbnails).
pub(super) fn update_file_facts(c: &Connection, file_id: &str, facts: &FileFacts) -> Result<()> {
    c.execute(
        "UPDATE files SET filename = ?2, size_bytes = ?3,
             duration_ms = COALESCE(?4, duration_ms),
             mediainfo_json = COALESCE(?5, mediainfo_json),
             manifest_json = COALESCE(?6, manifest_json)
         WHERE id = ?1",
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
             updated_at = excluded.updated_at",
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
            now_secs(),
        ],
    )?;
    Ok(())
}

/// Points a v1 id at a title (and file). An id once given keeps meaning the same thing:
/// only its edition (after a merge or split) and path are refreshed.
pub(super) fn set_alias(
    c: &Connection,
    v1_id: &str,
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
             rel_path = COALESCE(excluded.rel_path, rel_path)",
        params![
            v1_id,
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
        get_title(&self.lock(), id)
    }

    pub fn get_edition(&self, id: &str) -> Result<Option<Edition>> {
        get_edition(&self.lock(), id)
    }

    pub fn get_file(&self, id: &str) -> Result<Option<MediaFile>> {
        get_file(&self.lock(), id)
    }

    pub fn file_by_identity(&self, identity_key: &str) -> Result<Option<MediaFile>> {
        file_by_identity(&self.lock(), identity_key)
    }

    /// A title's editions, the default first.
    pub fn editions(&self, title_id: &str) -> Result<Vec<Edition>> {
        editions_of(&self.lock(), title_id)
    }

    pub fn files(&self, edition_id: &str) -> Result<Vec<MediaFile>> {
        files_of(&self.lock(), edition_id)
    }

    pub fn locations(&self, file_id: &str) -> Result<Vec<StorageLocation>> {
        locations_of(&self.lock(), file_id)
    }

    /// A show's seasons or a season's episodes, in order.
    pub fn children(&self, title_id: &str) -> Result<Vec<Title>> {
        children_of(&self.lock(), title_id)
    }

    /// Every title of a kind, by sort key.
    pub fn titles(&self, kind: TitleKind) -> Result<Vec<Title>> {
        titles_of_kind(&self.lock(), kind)
    }

    /// The server can play this title (or some episode of it) now.
    pub fn is_available(&self, title_id: &str) -> Result<bool> {
        title_available(&self.lock(), title_id)
    }

    pub fn create_title(&self, t: &NewTitle) -> Result<Title> {
        let c = self.lock();
        if let Some(p) = &t.parent_id {
            need_title(&c, p)?;
        }
        insert_title(&c, t)
    }

    pub fn create_edition(&self, title_id: &str, label: &str) -> Result<Edition> {
        let c = self.lock();
        let t = need_title(&c, title_id)?;
        if !t.kind.playable() {
            return Err(Error::Invalid(format!(
                "a {} has no editions",
                t.kind.as_str()
            )));
        }
        let seed = format!("{title_id}:{label}:{}", crate::library::old_watch::now());
        insert_edition(&c, title_id, label, &seed, &Timeline::default())
    }

    /// Records a file of an edition. Its `identity_key` must be new.
    pub fn add_file(
        &self,
        edition_id: &str,
        identity_key: &str,
        facts: &FileFacts,
    ) -> Result<MediaFile> {
        let c = self.lock();
        need_edition(&c, edition_id)?;
        if file_by_identity(&c, identity_key)?.is_some() {
            return Err(Error::Invalid(format!(
                "file {identity_key} is already in the library"
            )));
        }
        insert_file(&c, edition_id, identity_key, facts)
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

    /// How many seek thumbnails exist for a file.
    pub fn set_thumb_count(&self, file_id: &str, count: i64) -> Result<()> {
        let n = self.lock().execute(
            "UPDATE files SET thumb_count = ?2 WHERE id = ?1",
            params![file_id, count.max(0)],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("file {file_id}")));
        }
        Ok(())
    }

    pub fn set_edition_label(&self, edition_id: &str, label: &str) -> Result<()> {
        let n = self.lock().execute(
            "UPDATE editions SET label = ?2 WHERE id = ?1",
            params![edition_id, label],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("edition {edition_id}")));
        }
        Ok(())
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

    /// Records a phone's offline copy of a file.
    pub fn upsert_device_offline(&self, file_id: &str, device_id: &str) -> Result<()> {
        if device_id.is_empty() {
            return Err(Error::Invalid("a device id is needed".into()));
        }
        let c = self.lock();
        need_file(&c, file_id)?;
        let loc = LocationUpsert {
            device_id: device_id.to_string(),
            available: true,
            ..LocationUpsert::default()
        };
        upsert_location(&c, file_id, StorageKind::DeviceOffline, &loc)
    }

    pub fn remove_device_offline(&self, file_id: &str, device_id: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM storage_locations
             WHERE file_id = ?1 AND kind = 'device_offline' AND device_id = ?2",
            params![file_id, device_id],
        )?;
        Ok(())
    }

    /// A file now also lives in the library folder (downloaded from TorBox, say): it gains a
    /// `LocalPermanent` location and the v1 id of its path, and stays the same file in the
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
        let alias = crate::library::catalog::path_id(rel_path);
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

    /// Where to play a file from: the library folder, else TorBox with the sparse cache in
    /// front when there is one.
    pub fn best_storage_for_file(&self, file_id: &str) -> Result<Option<StorageChoice>> {
        best_storage(&self.lock(), file_id)
    }

    /// Pairs of this title's editions that run about as long (within 3%, or 2 minutes):
    /// hints for someone to merge by hand. Nothing is merged.
    pub fn suggested_edition_merges(&self, title_id: &str) -> Result<Vec<MergeSuggestion>> {
        merge_suggestions(&self.lock(), title_id)
    }

    /// Folds one edition into another of the same title, by hand: its files, v1 ids and every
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
        super::watch::merge_watch(&tx, &keep.id, &absorb.id)?;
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
        let seed = format!(
            "{}:split:{}",
            f.identity_key,
            crate::library::old_watch::now()
        );
        let new = insert_edition(&tx, &old.title_id, label, &seed, &timeline)?;
        tx.execute(
            "UPDATE files SET edition_id = ?1 WHERE id = ?2",
            params![new.id, f.id],
        )?;
        realign_aliases(&tx, &f.id)?;
        super::watch::split_watch(&tx, &old.id, &new.id, &f.id)?;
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

    /// Removes a title (and its editions/files) from the library when the user explicitly
    /// forgets an unavailable title.
    pub fn forget_title(&self, title_id: &str) -> Result<bool> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let n = tx.execute("DELETE FROM titles WHERE id = ?1", [title_id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// A title as `/api/v2` shows it: its editions with their files and where each is
    /// stored, merge hints, children, and (with a profile) watch progress.
    pub fn title_v2_json(&self, title_id: &str, profile_id: Option<&str>) -> Result<Value> {
        self.title_with_coverage(title_id, profile_id, &Default::default())
    }

    pub(crate) fn title_with_coverage(
        &self,
        title_id: &str,
        profile_id: Option<&str>,
        coverage: &std::collections::HashMap<String, i64>,
    ) -> Result<Value> {
        let c = self.lock();
        let t = need_title(&c, title_id)?;
        let mut v = t.to_json();
        v.push("available", title_available(&c, &t.id)?);
        if t.kind.playable() {
            let mut eds = Vec::new();
            for e in editions_of(&c, &t.id)? {
                let mut ev = e.to_json();
                ev.push("available", edition_available(&c, &e.id)?);
                let mut files = Vec::new();
                for f in files_of(&c, &e.id)? {
                    let mut fv = f.to_json();
                    let mut locs = locations_of(&c, &f.id)?;
                    let current = coverage.get(&f.id).copied();
                    if let Some(bytes) = current {
                        for loc in locs
                            .iter_mut()
                            .filter(|l| l.kind == StorageKind::ManagedSparseCache)
                        {
                            loc.cached_bytes = Some(bytes);
                            loc.available = bytes > 0;
                        }
                    }
                    let cached = current.or_else(|| {
                        locs.iter()
                            .filter(|l| l.kind == StorageKind::ManagedSparseCache && l.available)
                            .filter_map(|l| l.cached_bytes)
                            .max()
                    });
                    if let Some(b) = cached.filter(|_| f.size_bytes > 0) {
                        let ratio = (b as f64 / f.size_bytes as f64).clamp(0.0, 1.0);
                        fv.push("cache_coverage", (ratio * 1000.0).round() / 1000.0);
                    }
                    fv.push(
                        "locations",
                        locs.iter()
                            .map(StorageLocation::to_json)
                            .collect::<Vec<_>>(),
                    );
                    if let Some(best) = best_storage(&c, &f.id)? {
                        fv.push("best", best.primary.kind.as_str());
                    }
                    files.push(fv);
                }
                ev.push("files", files);
                if let Some(p) = profile_id {
                    if let Some(w) = super::watch::get_state(&c, p, &e.id)? {
                        ev.push("watch", w.to_json());
                    }
                }
                eds.push(ev);
            }
            v.push("editions", eds);
            let hints = merge_suggestions(&c, &t.id)?;
            if !hints.is_empty() {
                v.push(
                    "merge_suggestions",
                    hints
                        .iter()
                        .map(MergeSuggestion::to_json)
                        .collect::<Vec<_>>(),
                );
            }
        } else {
            let kids = children_of(&c, &t.id)?;
            v.push(
                "children",
                kids.iter().map(Title::to_json).collect::<Vec<_>>(),
            );
        }
        if let Some(p) = profile_id {
            v.push("watch", super::watch::title_summary(&c, p, &t)?.to_json());
        }
        Ok(v)
    }
}
