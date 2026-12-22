//! The library as the apps see it: shelves, one film's page, its copies.
//!
//! Every id the apps hold stands for something in the database (`v1_aliases`), and once given
//! it keeps its meaning: a library video has the `path_id` of its path (so a phone's offline
//! copies still match), a show or season its folder's, a TorBox file a lasting `cloud_…` id
//! (and its old `tb_<torrent>_<file>` id while that upload lasts). A film or episode is shown
//! in the edition the profile played last (else the default), from its best file, with that
//! edition's resume position.

use super::model::{Edition, MediaFile, StorageKind, StorageLocation, Title, TitleKind};
use super::progress::{available_titles, display_edition, watched_titles};
use super::store::{
    best_file_of_edition, children_of, editions_of, episodes_of_show, files_of, get_edition,
    get_file, get_title, locations_of, need_title, titles_of_kind,
};
use super::{Error, Library, Result};
use crate::json::Value;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashSet;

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

/// The id a file is shown under: the first one it was given (so it never changes under
/// a phone's offline copy, even after the file is promoted into the library).
fn file_app_id(c: &Connection, file_id: &str) -> Result<Option<String>> {
    let mut st = c.prepare_cached(
        "SELECT v1_id FROM v1_aliases WHERE file_id = ?1 AND kind <> 'legacy' \
         ORDER BY rowid LIMIT 1",
    )?;
    Ok(st.query_row([file_id], |r| r.get(0)).optional()?)
}

/// The id a show or season is shown under: its library folder's when it has one.
fn title_app_id(c: &Connection, title_id: &str) -> Result<String> {
    let mut st = c.prepare_cached(
        "SELECT v1_id FROM v1_aliases WHERE title_id = ?1 AND file_id IS NULL \
         ORDER BY rel_path IS NULL, rowid LIMIT 1",
    )?;
    let id: Option<String> = st.query_row([title_id], |r| r.get(0)).optional()?;
    Ok(id.unwrap_or_else(|| title_id.to_string()))
}

/// What a film or episode is shown as: the edition, its file, where that file is read from,
/// and the id.
struct Pick {
    edition: Edition,
    file: Option<MediaFile>,
    storage: Option<StorageLocation>,
    app_id: String,
}

fn pick(c: &Connection, profile: Option<&str>, t: &Title) -> Result<Option<Pick>> {
    let Some(edition) = display_edition(c, profile, &t.id)? else {
        return Ok(None);
    };
    let (file, storage) = match best_file_of_edition(c, &edition.id)? {
        Some((f, s)) => (Some(f), Some(s)),
        None => (files_of(c, &edition.id)?.into_iter().next(), None),
    };
    let app_id = match &file {
        Some(f) => file_app_id(c, &f.id)?,
        None => None,
    };
    let app_id = match app_id {
        Some(id) => id,
        None => title_app_id(c, &t.id)?,
    };
    Ok(Some(Pick {
        edition,
        file,
        storage,
        app_id,
    }))
}

/// A specific file (an id asked for by name) shown as its title.
fn pick_file(c: &Connection, app_id: &str, file: &MediaFile) -> Result<Option<Pick>> {
    let Some(edition) = get_edition(c, &file.edition_id)? else {
        return Ok(None);
    };
    Ok(Some(Pick {
        edition,
        storage: super::store::best_storage(c, &file.id)?,
        file: Some(file.clone()),
        app_id: app_id.to_string(),
    }))
}

fn span(start: f64, end: f64) -> Value {
    let mut o = Value::obj();
    o.push("start", start);
    o.push("end", end);
    o
}

/// Options: `deep` nests a show's seasons and a season's episodes; `slim` drops the cast
/// and chapters (poster rows and grids).
#[derive(Clone, Copy, Debug, Default)]
struct Shape {
    deep: bool,
    slim: bool,
}

/// A film or episode as the apps read it.
fn playable_json(
    c: &Connection,
    profile: Option<&str>,
    t: &Title,
    p: &Pick,
    shape: Shape,
    parent_show: Option<(&str, &Title)>,
) -> Result<Value> {
    let mut v = Value::obj();
    v.push("id", p.app_id.as_str());
    v.push("type", t.kind.as_str());
    let local = p
        .storage
        .as_ref()
        .is_some_and(|s| s.kind == StorageKind::LocalPermanent);
    v.push(
        "source",
        if local || p.storage.is_none() {
            "local"
        } else {
            "torbox"
        },
    );
    v.push("title", t.title.as_str());
    if t.year != 0 {
        v.push("year", t.year);
    }
    let loaded_show = match (&t.show_id, parent_show) {
        (Some(_), Some(_)) | (None, _) => None,
        (Some(show_id), None) => Some((title_app_id(c, show_id)?, get_title(c, show_id)?)),
    };
    let show_ref: Option<(&str, Option<&Title>)> = match (&t.show_id, parent_show, &loaded_show) {
        (Some(_), Some((vid, s)), _) => Some((vid, Some(s))),
        (Some(_), None, Some((vid, s))) => Some((vid.as_str(), s.as_ref())),
        _ => None,
    };
    if let Some((show_vid, show)) = show_ref {
        v.push("show_id", show_vid);
        if let Some(show) = show {
            v.push("show", show.title.as_str());
        }
    }
    if let Some(s) = t.season_num.filter(|&s| s != 0) {
        v.push("season", s);
    }
    if let Some(e) = t.episode_num.filter(|&e| e != 0) {
        v.push("episode", e);
    }
    v.push("added", p.file.as_ref().map_or(t.added_at, |f| f.added_at));
    if let Some(f) = &p.file {
        if f.size_bytes != 0 {
            v.push("size", f.size_bytes);
        }
        if let Some(mut info) = f.mediainfo.clone() {
            if shape.slim {
                info.remove("chapters");
            }
            v.push("info", info);
        }
        let subs: Vec<Value> = f
            .manifest
            .as_ref()
            .and_then(|m| m.get("subs"))
            .map(|s| {
                s.arr()
                    .iter()
                    .map(|s| {
                        let mut s = s.clone();
                        s.remove("file");
                        s
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !subs.is_empty() {
            v.push("subs", subs);
        }
    }
    if let Some((a, b)) = p.edition.intro {
        v.push("intro", span(a, b));
    }
    if let Some((a, b)) = p.edition.credits {
        v.push("credits", span(a, b));
    }
    if let Some(n) = p.file.as_ref().map(|f| f.thumb_count).filter(|&n| n > 0) {
        v.push("thumbs", n);
    }
    let mut meta = t.metadata.clone();
    if let Some((_, Some(show))) = show_ref {
        if let Some(show_meta) = &show.metadata {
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
    }
    if let Some(mut m) = meta {
        if shape.slim {
            m.remove("cast");
        }
        v.push("meta", m);
    }
    if let Some(profile) = profile {
        if let Some(w) = super::progress::get_state(c, profile, &p.edition.id)? {
            v.push("watch", w.for_app());
        }
    }
    // The database's ids, and TorBox's current ids for apps that still ask for those.
    v.push("title_id", t.id.as_str());
    v.push("edition_id", p.edition.id.as_str());
    if p.edition.label != "Default" {
        v.push("edition", p.edition.label.as_str());
    }
    if let Some(s) = p.storage.as_ref().filter(|_| !local) {
        if let (Some(tid), Some(fid)) = (s.torbox_torrent_id, s.torbox_file_id) {
            v.push("torrent_id", tid);
            v.push("file_id", fid);
        }
    }
    Ok(v)
}

/// A show or season as the apps read it: what the server can play of it, counted and summed.
fn group_json(
    c: &Connection,
    profile: Option<&str>,
    t: &Title,
    avail: &HashSet<String>,
    watched: Option<&HashSet<String>>,
    shape: Shape,
    parent_show: Option<(&str, &Title)>,
) -> Result<Value> {
    let eps: Vec<Title> = match t.kind {
        TitleKind::Show => episodes_of_show(c, &t.id)?,
        _ => children_of(c, &t.id)?,
    }
    .into_iter()
    .filter(|e| avail.contains(&e.id))
    .collect();
    let keep_picks = shape.deep && t.kind == TitleKind::Season;
    let mut picks: Vec<Option<Pick>> = if keep_picks {
        Vec::with_capacity(eps.len())
    } else {
        Vec::new()
    };
    let mut added = 0i64;
    let mut size = 0i64;
    let mut unseen = 0usize;
    let mut local = false;
    for ep in &eps {
        let picked = pick(c, profile, ep)?;
        if let Some(p) = &picked {
            if let Some(f) = &p.file {
                local |= p
                    .storage
                    .as_ref()
                    .is_some_and(|s| s.kind == StorageKind::LocalPermanent);
                added = added.max(f.added_at);
                size += f.size_bytes;
            }
        }
        if keep_picks {
            picks.push(picked);
        }
        if watched.is_none_or(|w| !w.contains(&ep.id)) {
            unseen += 1;
        }
    }
    let my_app_id = title_app_id(c, &t.id)?;
    let mut v = Value::obj();
    v.push("id", my_app_id.as_str());
    v.push("type", t.kind.as_str());
    v.push("source", if local { "local" } else { "torbox" });
    v.push("title", t.title.as_str());
    if t.year != 0 {
        v.push("year", t.year);
    }
    let loaded_show = match (
        t.show_id.as_ref().filter(|_| t.kind == TitleKind::Season),
        parent_show,
    ) {
        (Some(_), Some(_)) | (None, _) => None,
        (Some(show_id), None) => Some((title_app_id(c, show_id)?, get_title(c, show_id)?)),
    };
    let season_show: Option<(&str, &Title)> = match (
        t.show_id.as_ref().filter(|_| t.kind == TitleKind::Season),
        parent_show,
        &loaded_show,
    ) {
        (Some(_), Some(ps), _) => Some(ps),
        (Some(_), None, Some((vid, Some(s)))) => Some((vid.as_str(), s)),
        _ => None,
    };
    if let Some((show_vid, show)) = season_show {
        v.push("show_id", show_vid);
        v.push("show", show.title.as_str());
    } else if let Some((show_vid, None)) = &loaded_show {
        v.push("show_id", show_vid.as_str());
    }
    if let Some(s) = t.season_num.filter(|&s| s != 0) {
        v.push("season", s);
    }
    v.push("added", added);
    if size != 0 {
        v.push("size", size);
    }
    v.push("count", eps.len());
    if let Some(mut m) = t.metadata.clone() {
        if shape.slim {
            m.remove("cast");
        }
        v.push("meta", m);
    }
    if unseen != 0 {
        v.push("unseen", unseen);
    }
    v.push("title_id", t.id.as_str());
    if shape.deep && t.kind == TitleKind::Show {
        let mut seasons = Vec::new();
        for s in children_of(c, &t.id)? {
            let has = eps.iter().any(|e| e.parent_id.as_deref() == Some(&s.id));
            if has {
                seasons.push(group_json(
                    c,
                    profile,
                    &s,
                    avail,
                    watched,
                    shape,
                    Some((my_app_id.as_str(), t)),
                )?);
            }
        }
        v.push("seasons", seasons);
    }
    if shape.deep && t.kind == TitleKind::Season {
        let mut out = Vec::with_capacity(eps.len());
        for (ep, picked) in eps.iter().zip(picks) {
            if let Some(p) = picked {
                out.push(playable_json(
                    c,
                    profile,
                    ep,
                    &p,
                    Shape::default(),
                    season_show,
                )?);
            }
        }
        v.push("episodes", out);
    }
    Ok(v)
}

fn title_json(
    c: &Connection,
    profile: Option<&str>,
    t: &Title,
    avail: &HashSet<String>,
    watched: Option<&HashSet<String>>,
    shape: Shape,
) -> Result<Option<Value>> {
    if t.kind.playable() {
        match pick(c, profile, t)? {
            Some(p) => Ok(Some(playable_json(c, profile, t, &p, shape, None)?)),
            None => Ok(None),
        }
    } else {
        Ok(Some(group_json(
            c, profile, t, avail, watched, shape, None,
        )?))
    }
}

impl Library {
    /// What an id the apps know names: the title, and for a film or episode id its exact file, edition
    /// and storage locations.
    pub fn by_app_id(&self, app_id: &str) -> Result<Option<Found>> {
        resolve(&self.lock(), app_id)
    }

    /// The id a title is shown under.
    pub fn app_id_of(&self, profile_id: Option<&str>, title_id: &str) -> Result<String> {
        let c = self.lock();
        let t = need_title(&c, title_id)?;
        if t.kind.playable() {
            if let Some(p) = pick(&c, profile_id, &t)? {
                return Ok(p.app_id);
            }
        }
        title_app_id(&c, &t.id)
    }

    /// The films, or the shows, with something the server can play, by title. With a `query`,
    /// only those whose name or cast has it.
    pub fn shelf(
        &self,
        profile: Option<&str>,
        kind: TitleKind,
        query: Option<&str>,
    ) -> Result<Vec<Value>> {
        let c = self.lock();
        let avail = available_titles(&c)?;
        let watched = match (kind.playable(), profile) {
            (false, Some(p)) => Some(watched_titles(&c, p)?),
            _ => None,
        };
        let shape = Shape {
            deep: false,
            slim: true,
        };
        let mut out = Vec::new();
        for t in titles_of_kind(&c, kind)? {
            if let Some(q) = query {
                let matches = |s: &str| crate::library::names::norm_title(s).contains(q);
                if q.is_empty()
                    || !(matches(&t.title)
                        || t.metadata.as_ref().is_some_and(|m| {
                            matches(m.s("title"))
                                || m.get("cast").is_some_and(|cast| {
                                    cast.arr().iter().any(|p| matches(p.s("name")))
                                })
                        }))
                {
                    continue;
                }
            }
            let has = match kind {
                TitleKind::Movie => avail.contains(&t.id),
                _ => super::store::title_available(&c, &t.id)?,
            };
            if has {
                if let Some(v) = title_json(&c, profile, &t, &avail, watched.as_ref(), shape)? {
                    out.push(v);
                }
            }
        }
        Ok(out)
    }

    /// One item, by id: a film or episode id shows that exact file; a show or season
    /// comes with its seasons or episodes. `None` for an unknown id.
    pub fn item_for_app(&self, profile_id: Option<&str>, app_id: &str) -> Result<Option<Value>> {
        let c = self.lock();
        let Some(r) = resolve(&c, app_id)? else {
            return Ok(None);
        };
        let avail = available_titles(&c)?;
        let deep = Shape {
            deep: true,
            slim: false,
        };
        if let Some(f) = &r.file {
            // An old TorBox id is answered under the file's lasting id.
            let shown = if r.alias.kind == "legacy" {
                file_app_id(&c, &f.id)?.unwrap_or_else(|| app_id.to_string())
            } else {
                app_id.to_string()
            };
            return match pick_file(&c, &shown, f)? {
                Some(p) => Ok(Some(playable_json(
                    &c, profile_id, &r.title, &p, deep, None,
                )?)),
                None => Ok(None),
            };
        }
        let watched = match (!r.title.kind.playable(), profile_id) {
            (true, Some(p)) => Some(watched_titles(&c, p)?),
            _ => None,
        };
        title_json(&c, profile_id, &r.title, &avail, watched.as_ref(), deep)
    }

    /// Every copy of the film or episode `app_id` names that the server can play, as the apps read them,
    /// the heaviest first. The one asked for says so (`asked`): it may have other ids too.
    pub fn copies_for_app(&self, profile_id: Option<&str>, app_id: &str) -> Result<Vec<Value>> {
        let c = self.lock();
        let Some(r) = resolve(&c, app_id)? else {
            return Ok(Vec::new());
        };
        let shape = Shape {
            deep: false,
            slim: true,
        };
        let mut copies = Vec::new();
        for e in editions_of(&c, &r.title.id)? {
            for f in files_of(&c, &e.id)? {
                let id = file_app_id(&c, &f.id)?;
                let Some(p) = id.map(|id| pick_file(&c, &id, &f)).transpose()?.flatten() else {
                    continue;
                };
                if p.storage.is_some() {
                    let mut item = playable_json(&c, profile_id, &r.title, &p, shape, None)?;
                    if r.file.as_ref().is_some_and(|asked| asked.id == f.id) {
                        item.push("asked", true);
                    }
                    copies.push((f.size_bytes, item));
                }
            }
        }
        copies.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
        Ok(copies.into_iter().map(|(_, item)| item).collect())
    }

    /// Continue Watching as the apps show it, newest first.
    pub fn continue_watching_for_app(&self, profile_id: &str, limit: usize) -> Result<Vec<Value>> {
        let entries = self.continue_watching(profile_id, limit)?;
        let c = self.lock();
        let shape = Shape {
            deep: false,
            slim: true,
        };
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            let t = need_title(&c, &e.title_id)?;
            let Some(edition) = get_edition(&c, &e.edition_id)? else {
                continue;
            };
            let (file, storage) = match best_file_of_edition(&c, &edition.id)? {
                Some((f, s)) => (Some(f), Some(s)),
                None => continue,
            };
            let app_id = match file.as_ref().map(|f| file_app_id(&c, &f.id)).transpose()? {
                Some(Some(id)) => id,
                _ => title_app_id(&c, &t.id)?,
            };
            let p = Pick {
                edition,
                file,
                storage,
                app_id,
            };
            out.push(playable_json(&c, Some(profile_id), &t, &p, shape, None)?);
        }
        Ok(out)
    }
}
