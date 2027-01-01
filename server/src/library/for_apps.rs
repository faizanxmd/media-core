//! The library as the apps see it: shelves, one film's page, its copies.
//!
//! Every id the apps hold stands for something in the database (`v1_aliases`), and once given
//! it keeps its meaning: a library video has the `path_id` of its path (so a phone's offline
//! copies still match), a show or season its folder's, a TorBox file a lasting `cloud_…` id
//! (and its old `tb_<torrent>_<file>` id while that upload lasts). A film or episode is shown
//! in the edition the profile played last (else the default), from its best file. How far the
//! profile is in it is the title's: another copy goes on where the last one stopped.

use super::model::{
    many, span_json, Cells, Edition, MediaFile, StorageKind, StorageLocation, Stored, Title,
    TitleKind,
};
use super::progress::WatchState;
use super::store::{children_of, get_edition, get_file, locations_of, need_title};
use super::{Error, Library, Result};
use crate::library::names::norm_title;
use rusqlite::{params, Connection, OptionalExtension};
use shared::json::Value;
use std::collections::HashMap;

/// An id the apps know, and what it names.
#[derive(Clone, Debug, PartialEq)]
pub struct AppId {
    pub app_id: String,
    /// movie, show, season, episode, or legacy (an old TorBox id).
    pub kind: String,
    pub title_id: String,
    pub edition_id: Option<String>,
    pub file_id: Option<String>,
    pub rel_path: Option<String>,
}

/// What an id names: the title, and for a film or episode id the exact file, its edition
/// and where it is stored.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub alias: AppId,
    pub title: Title,
    pub edition: Option<Edition>,
    pub file: Option<MediaFile>,
    pub locations: Vec<StorageLocation>,
}

fn get_alias(c: &Connection, app_id: &str) -> Result<Option<AppId>> {
    let mut st = c.prepare_cached(
        "SELECT v1_id, kind, title_id, edition_id, file_id, rel_path FROM v1_aliases \
         WHERE v1_id = ?1",
    )?;
    Ok(st
        .query_row([app_id], |r| {
            Ok(AppId {
                app_id: r.get(0)?,
                kind: r.get(1)?,
                title_id: r.get(2)?,
                edition_id: r.get(3)?,
                file_id: r.get(4)?,
                rel_path: r.get(5)?,
            })
        })
        .optional()?)
}

fn resolve(c: &Connection, app_id: &str) -> Result<Option<Found>> {
    let Some(alias) = get_alias(c, app_id)? else {
        return Ok(None);
    };
    let file = match &alias.file_id {
        Some(f) => get_file(c, f)?,
        None => None,
    };
    // The file's edition is the truth; the alias's copy only matters without a file.
    let edition = match (&file, &alias.edition_id) {
        (Some(f), _) => get_edition(c, &f.edition_id)?,
        (None, Some(e)) => get_edition(c, e)?,
        (None, None) => None,
    };
    let title_id = edition
        .as_ref()
        .map_or(alias.title_id.as_str(), |e| e.title_id.as_str());
    let title = need_title(c, title_id)?;
    let locations = match &file {
        Some(f) => locations_of(c, &f.id)?,
        None => Vec::new(),
    };
    Ok(Some(Found {
        alias,
        title,
        edition,
        file,
        locations,
    }))
}

/// What an app's id names, which must be something.
pub(super) fn need_app_id(c: &Connection, app_id: &str) -> Result<Found> {
    resolve(c, app_id)?.ok_or_else(|| Error::NotFound(format!("id {app_id}")))
}

/// The id a file (`f`) is shown under: the first one it was given (so it never changes under
/// a phone's offline copy, even after the file is promoted into the library).
const FILE_APP_ID: &str = "(SELECT v1_id FROM v1_aliases WHERE file_id = f.id \
    AND kind <> 'legacy' ORDER BY rowid LIMIT 1)";
/// The id a title (`t`) is shown under without a file: its library folder's when it has one.
const TITLE_APP_ID: &str = "COALESCE((SELECT v1_id FROM v1_aliases WHERE title_id = t.id \
    AND file_id IS NULL ORDER BY rel_path IS NULL, rowid LIMIT 1), t.id)";

/// Every copy of the films and episodes in `only`, numbered from the one to show (`n` = 1):
/// what can be played before what can't, then the edition the profile (`?1`) played last,
/// the default one, a file in the library folder, and the oldest. `per` is what each count
/// starts afresh for.
fn copies(per: &str, only: &str) -> String {
    format!(
        "WITH copies AS (
           SELECT e.title_id AS title, e.id AS edition, f.id AS file, l.id AS place,
             row_number() OVER (PARTITION BY {per} ORDER BY l.id IS NULL, w.updated_at DESC,
               e.is_default DESC, e.created_at, e.rowid, l.kind = 'torbox_remote',
               f.added_at, f.rowid, l.id) AS n
           FROM editions e
             LEFT JOIN files f ON f.edition_id = e.id
             LEFT JOIN storage_locations l ON l.file_id = f.id AND l.available = 1
               AND l.kind IN ('local_permanent', 'torbox_remote')
             LEFT JOIN watch_state w ON w.edition_id = e.id AND w.profile_id = ?1
           WHERE {only})"
    )
}

/// A film or episode as it is shown: the edition, its file, where that file is read from (if
/// it can be), how far the profile is in it, and the id.
struct Shown {
    title: Title,
    edition: Edition,
    file: Option<MediaFile>,
    storage: Option<StorageLocation>,
    watch: Option<WatchState>,
    app_id: String,
}

/// The films and episodes in `only` (which may ask for `?2`), in order.
fn shown(
    c: &Connection,
    profile: Option<&str>,
    per: &str,
    only: &str,
    what: &str,
) -> Result<Vec<Shown>> {
    let sql = format!(
        "{} SELECT {}, {}, {}, {}, {}, COALESCE({FILE_APP_ID}, {TITLE_APP_ID})
         FROM copies c
           JOIN titles t ON t.id = c.title
           JOIN editions e ON e.id = c.edition
           LEFT JOIN files f ON f.id = c.file
           LEFT JOIN storage_locations l ON l.id = c.place
           LEFT JOIN watch_state w ON w.rowid = (SELECT rowid FROM watch_state
             WHERE profile_id = ?1 AND title_id = c.title ORDER BY updated_at DESC LIMIT 1)
         WHERE c.n = 1
         ORDER BY t.season_num = 0, t.season_num, t.episode_num, t.sort_key, t.year, t.rowid",
        copies(per, only),
        Title::columns_of("t"),
        Edition::columns_of("e"),
        MediaFile::columns_of("f"),
        StorageLocation::columns_of("l"),
        WatchState::columns_of("w"),
    );
    let mut st = c.prepare_cached(&sql)?;
    let rows = st.query_map(params![profile, what], |r| {
        let mut cells = Cells::of(r);
        Ok(Shown {
            title: Title::read(&mut cells)?,
            edition: Edition::read(&mut cells)?,
            file: cells.maybe()?,
            storage: cells.maybe()?,
            watch: cells.maybe()?,
            app_id: cells.take()?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The edition a profile sees of a title.
pub(super) fn edition_shown(c: &Connection, profile: &str, title: &str) -> Result<Option<String>> {
    let sql = format!(
        "{} SELECT edition FROM copies WHERE n = 1",
        copies("e.title_id", "e.title_id = ?2")
    );
    let mut st = c.prepare_cached(&sql)?;
    Ok(st.query_row([profile, title], |r| r.get(0)).optional()?)
}

fn show_title(c: &Connection, profile: Option<&str>, title: &str) -> Result<Option<Shown>> {
    let found = shown(c, profile, "e.title_id", "e.title_id = ?2", title)?;
    Ok(found.into_iter().next())
}

pub(super) fn other_copy(c: &Connection, app_id: &str) -> Result<Option<String>> {
    let Some(alias) = get_alias(c, app_id)?.filter(|a| a.file_id.is_none()) else {
        return Ok(None);
    };
    if !need_title(c, &alias.title_id)?.kind.playable() {
        return Ok(None);
    }
    let other = show_title(c, None, &alias.title_id)?;
    Ok(other.filter(|p| p.storage.is_some()).map(|p| p.app_id))
}

/// What the server can play of a show or season, counted and summed.
#[derive(Default)]
struct Tally {
    episodes: i64,
    unseen: i64,
    size: i64,
    added: i64,
    local: bool,
}

/// The tallies of shows (`per` is `show_id`) or seasons (`parent_id`) in `only`.
fn tallies(
    c: &Connection,
    profile: Option<&str>,
    per: &str,
    only: &str,
    what: &str,
) -> Result<HashMap<String, Tally>> {
    let episodes =
        format!("e.title_id IN (SELECT id FROM titles WHERE kind = 'episode' AND {only})");
    let sql = format!(
        "{} SELECT t.{per}, COUNT(*),
             SUM(NOT EXISTS (SELECT 1 FROM watch_state WHERE profile_id = ?1
                 AND title_id = t.id AND watched = 1)),
             SUM(f.size_bytes), MAX(f.added_at), MAX(l.kind = 'local_permanent')
         FROM copies c JOIN titles t ON t.id = c.title JOIN files f ON f.id = c.file
           JOIN storage_locations l ON l.id = c.place
         WHERE c.n = 1 GROUP BY 1",
        copies("e.title_id", &episodes),
    );
    let mut st = c.prepare_cached(&sql)?;
    let rows = st.query_map(params![profile, what], |r| {
        let tally = Tally {
            episodes: r.get(1)?,
            unseen: r.get(2)?,
            size: r.get(3)?,
            added: r.get(4)?,
            local: r.get(5)?,
        };
        Ok((r.get(0)?, tally))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn title_app_id(c: &Connection, title_id: &str) -> Result<String> {
    let sql = format!("SELECT {TITLE_APP_ID} FROM titles t WHERE t.id = ?1");
    let id = c.prepare_cached(&sql)?.query_row([title_id], |r| r.get(0));
    Ok(id.optional()?.unwrap_or_else(|| title_id.to_string()))
}

/// The show a season or episode is of, and the id the apps know it by.
type Show = (String, Title);

fn show_of(c: &Connection, t: &Title) -> Result<Option<Show>> {
    match &t.show_id {
        Some(id) => Ok(Some((title_app_id(c, id)?, need_title(c, id)?))),
        None => Ok(None),
    }
}

/// What every title says first.
fn begin(id: &str, t: &Title, local: bool, show: Option<&Show>) -> Value {
    let mut v = Value::obj();
    v.push("id", id);
    v.push("type", t.kind.as_str());
    v.push("source", if local { "local" } else { "torbox" });
    v.push("title", t.title.as_str());
    if t.year != 0 {
        v.push("year", t.year);
    }
    if let Some((id, show)) = show {
        v.push("show_id", id.as_str());
        v.push("show", show.title.as_str());
    }
    if let Some(s) = t.season_num.filter(|&s| s != 0) {
        v.push("season", s);
    }
    v
}

/// How much is said: a whole page (a show's with its seasons, a season's with its episodes),
/// or a place on a shelf, without the cast and chapters.
#[derive(Clone, Copy, PartialEq)]
enum As {
    Page,
    Poster,
}

/// How many scrub pictures there are of films whose strip is still being made, by file.
type StripsSoFar = HashMap<String, i64>;

/// A film or episode as the apps read it.
fn playable_json(p: Shown, show: Option<&Show>, how: As, strips: &StripsSoFar) -> Value {
    let t = p.title;
    let cloud = p.storage.filter(|s| s.kind != StorageKind::LocalPermanent);
    let mut v = begin(&p.app_id, &t, cloud.is_none(), show);
    if let Some(e) = t.episode_num.filter(|&e| e != 0) {
        v.push("episode", e);
    }
    v.push("added", p.file.as_ref().map_or(t.added_at, |f| f.added_at));
    let mut pictures = (0, false);
    if let Some(f) = p.file {
        if f.size_bytes != 0 {
            v.push("size", f.size_bytes);
        }
        if let Some(mut info) = f.mediainfo {
            if how == As::Poster {
                info.remove("chapters");
            }
            v.push("info", info);
        }
        let subs = f.manifest.as_ref().and_then(|m| m.get("subs"));
        let mut subs = subs.map_or(Vec::new(), |s| s.arr().to_vec());
        for sub in &mut subs {
            sub.remove("file");
        }
        if !subs.is_empty() {
            v.push("subs", subs);
        }
        pictures = match f.thumb_count {
            0 => (strips.get(&f.id).copied().unwrap_or(0), true),
            all => (all, false),
        };
    }
    if let Some(intro) = p.edition.intro {
        v.push("intro", span_json(intro));
    }
    if let Some(credits) = p.edition.credits {
        v.push("credits", span_json(credits));
    }
    if pictures.0 > 0 {
        v.push("thumbs", pictures.0);
        if pictures.1 {
            v.push("thumbs_partial", true);
        }
    }
    let mut meta = t.metadata;
    if let Some(show_meta) = show.and_then(|(_, show)| show.metadata.as_ref()) {
        let m = meta.get_or_insert_with(Value::obj);
        for key in ["poster", "backdrop", "cert", "logo"] {
            if m.s(key).is_empty() && !show_meta.s(key).is_empty() {
                m.set(key, show_meta.s(key));
            }
        }
        if !show_meta.s("title").is_empty() {
            v.set("show", show_meta.s("title"));
        }
    }
    if let Some(mut m) = meta {
        if how == As::Poster {
            m.remove("cast");
        }
        v.push("meta", m);
    }
    if let Some(w) = p.watch {
        v.push("watch", w.for_app());
    }
    // The database's ids, and TorBox's current ids for apps that still ask for those.
    v.push("title_id", t.id);
    v.push("edition_id", p.edition.id);
    if p.edition.label != "Default" {
        v.push("edition", p.edition.label);
    }
    if let Some((torrent, file)) = cloud.and_then(|s| s.torbox_torrent_id.zip(s.torbox_file_id)) {
        v.push("torrent_id", torrent);
        v.push("file_id", file);
    }
    v
}

/// A show or season as the apps read it.
fn group_json(
    c: &Connection,
    mut t: Title,
    tally: &Tally,
    show: Option<&Show>,
    how: As,
) -> Result<Value> {
    let id = title_app_id(c, &t.id)?;
    let mut v = begin(&id, &t, tally.local, show);
    v.push("added", tally.added);
    if tally.size != 0 {
        v.push("size", tally.size);
    }
    v.push("count", tally.episodes);
    if let Some(mut m) = t.metadata.take() {
        if how == As::Poster {
            m.remove("cast");
        }
        v.push("meta", m);
    }
    if tally.unseen != 0 {
        v.push("unseen", tally.unseen);
    }
    v.push("title_id", t.id);
    Ok(v)
}

/// A season with its episodes.
fn season_json(
    c: &Connection,
    profile: Option<&str>,
    season: Title,
    show: &Show,
    strips: &StripsSoFar,
) -> Result<Value> {
    let only = "e.title_id IN (SELECT id FROM titles WHERE parent_id = ?2)";
    let episodes = shown(c, profile, "e.title_id", only, &season.id)?;
    let tally = tallies(c, profile, "parent_id", "parent_id = ?2", &season.id)?;
    let tally = tally.into_values().next().unwrap_or_default();
    let mut v = group_json(c, season, &tally, Some(show), As::Page)?;
    let episodes = episodes.into_iter().filter(|e| e.storage.is_some());
    let episodes = episodes.map(|e| playable_json(e, Some(show), As::Page, strips));
    v.push("episodes", episodes.collect::<Vec<_>>());
    Ok(v)
}

/// A show with its seasons.
fn show_json(
    c: &Connection,
    profile: Option<&str>,
    show: Title,
    strips: &StripsSoFar,
) -> Result<Value> {
    let tally = tallies(c, profile, "show_id", "show_id = ?2", &show.id)?;
    let tally = tally.into_values().next().unwrap_or_default();
    let me = (title_app_id(c, &show.id)?, show.clone());
    let mut v = group_json(c, show, &tally, None, As::Page)?;
    let mut seasons = Vec::new();
    for season in children_of(c, &me.1.id)? {
        let season = season_json(c, profile, season, &me, strips)?;
        if season.n("count") > 0.0 {
            seasons.push(season);
        }
    }
    v.push("seasons", seasons);
    Ok(v)
}

/// What a search looks through: a title's names and its cast, a line each.
fn searched(t: &Title) -> String {
    let mut lines = norm_title(&t.title);
    if let Some(m) = &t.metadata {
        let cast = m.get("cast").map(Value::arr).unwrap_or_default();
        for name in std::iter::once(m.s("title")).chain(cast.iter().map(|p| p.s("name"))) {
            lines.push('\n');
            lines.push_str(&norm_title(name));
        }
    }
    lines
}

impl Library {
    /// What an id the apps know names: the title, and for a film or episode id its exact file, edition
    /// and storage locations.
    pub fn by_app_id(&self, app_id: &str) -> Result<Option<Found>> {
        resolve(&*self.read()?, app_id)
    }

    /// For the id of a film or episode whose file was deleted: the id of the title's other
    /// copy, when there is one to play.
    pub fn other_copy(&self, app_id: &str) -> Result<Option<String>> {
        other_copy(&*self.read()?, app_id)
    }

    /// The id a title is shown under.
    pub fn app_id_of(&self, profile_id: Option<&str>, title_id: &str) -> Result<String> {
        let c = self.read()?;
        let film = show_title(&c, profile_id, title_id)?;
        film.map_or_else(|| title_app_id(&c, title_id), |p| Ok(p.app_id))
    }

    /// The films, or the shows, with something the server can play, by title.
    pub fn shelf(&self, profile: Option<&str>, kind: TitleKind) -> Result<Vec<Value>> {
        self.shelf_of(profile, kind, "kind = ?2", kind.as_str())
    }

    /// Those whose name or cast has `text` (as `norm_title` writes it).
    pub fn search(&self, profile: Option<&str>, kind: TitleKind, text: &str) -> Result<Vec<Value>> {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let version = self.version()?;
        let mut names = self.names.lock().unwrap_or_else(|p| p.into_inner());
        if names.version != Some(version) {
            let titles: Vec<Title> = many(&*self.read()?, "WHERE kind IN ('movie', 'show')", [])?;
            let lines = titles.iter().map(|t| (t.id.clone(), searched(t)));
            names.lines = lines.collect();
            names.version = Some(version);
        }
        let hits = names.lines.iter().filter(|(_, lines)| lines.contains(text));
        let hits: Vec<Value> = hits.map(|(id, _)| id.as_str().into()).collect();
        drop(names);
        let only = format!(
            "kind = '{}' AND id IN (SELECT value FROM json_each(?2))",
            kind.as_str()
        );
        self.shelf_of(profile, kind, &only, &Value::Arr(hits).to_json())
    }

    fn shelf_of(
        &self,
        profile: Option<&str>,
        kind: TitleKind,
        only: &str,
        what: &str,
    ) -> Result<Vec<Value>> {
        let strips = self.strips_so_far();
        let c = self.read()?;
        if kind == TitleKind::Movie {
            let only = format!("e.title_id IN (SELECT id FROM titles WHERE {only})");
            let films = shown(&c, profile, "e.title_id", &only, what)?;
            let films = films.into_iter().filter(|p| p.storage.is_some());
            return Ok(films
                .map(|p| playable_json(p, None, As::Poster, &strips))
                .collect());
        }
        let tallies = tallies(&c, profile, "show_id", "?2 = ''", "")?;
        let shows = format!("WHERE {only} ORDER BY sort_key, year, rowid");
        let mut out = Vec::new();
        for show in many::<Title>(&c, &shows, ["", what])? {
            if let Some(tally) = tallies.get(&show.id) {
                out.push(group_json(&c, show, tally, None, As::Poster)?);
            }
        }
        Ok(out)
    }

    /// One item, by id: a film or episode id shows that exact file, or the title's other copy
    /// if that file was deleted; a show or season comes with its seasons or episodes. `None`
    /// for an unknown id, or a deleted film.
    pub fn item_for_app(&self, profile_id: Option<&str>, app_id: &str) -> Result<Option<Value>> {
        let strips = self.strips_so_far();
        let c = self.read()?;
        let Some(alias) = get_alias(&c, app_id)? else {
            return Ok(None);
        };
        if let Some(file) = &alias.file_id {
            let found = shown(&c, profile_id, "f.id", "f.id = ?2", file)?;
            let Some(mut p) = found.into_iter().next() else {
                return Ok(None);
            };
            // An old TorBox id is answered under the file's lasting id.
            if alias.kind != "legacy" {
                p.app_id = app_id.to_string();
            }
            let show = show_of(&c, &p.title)?;
            return Ok(Some(playable_json(p, show.as_ref(), As::Page, &strips)));
        }
        let t = need_title(&c, &alias.title_id)?;
        Ok(match (t.kind, show_of(&c, &t)?) {
            (TitleKind::Show, _) => Some(show_json(&c, profile_id, t, &strips)?),
            (TitleKind::Season, Some(show)) => {
                Some(season_json(&c, profile_id, t, &show, &strips)?)
            }
            (_, show) => show_title(&c, profile_id, &t.id)?
                .filter(|p| p.storage.is_some())
                .map(|p| playable_json(p, show.as_ref(), As::Page, &strips)),
        })
    }

    /// Every copy of the film or episode `app_id` names that the server can play, as the apps read them,
    /// the heaviest first. The one asked for says so (`asked`): it may have other ids too.
    pub fn copies_for_app(&self, profile_id: Option<&str>, app_id: &str) -> Result<Vec<Value>> {
        let strips = self.strips_so_far();
        let c = self.read()?;
        let Some(alias) = get_alias(&c, app_id)? else {
            return Ok(Vec::new());
        };
        let only = "e.title_id = ?2 AND f.id IS NOT NULL";
        let mut copies = shown(&c, profile_id, "f.id", only, &alias.title_id)?;
        copies.retain(|p| p.storage.is_some());
        copies.sort_by_key(|p| std::cmp::Reverse(p.file.as_ref().map(|f| f.size_bytes)));
        let mut out = Vec::with_capacity(copies.len());
        for p in copies {
            let asked =
                alias.file_id.is_some() && alias.file_id == p.file.as_ref().map(|f| f.id.clone());
            let show = show_of(&c, &p.title)?;
            let mut item = playable_json(p, show.as_ref(), As::Poster, &strips);
            if asked {
                item.push("asked", true);
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Continue Watching as the apps show it, newest first.
    pub fn continue_watching_for_app(&self, profile_id: &str, limit: usize) -> Result<Vec<Value>> {
        let entries = self.continue_watching(profile_id, limit)?;
        let strips = self.strips_so_far();
        let c = self.read()?;
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            let p = shown(&c, Some(profile_id), "e.id", "e.id = ?2", &e.edition_id)?;
            for p in p.into_iter().filter(|p| p.storage.is_some()) {
                let show = show_of(&c, &p.title)?;
                out.push(playable_json(p, show.as_ref(), As::Poster, &strips));
            }
        }
        Ok(out)
    }
}
