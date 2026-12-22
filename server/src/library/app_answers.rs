//! The library as `/api/v1` shows it, so the TV, phone, Mac and web apps work unchanged.
//!
//! Every v1 id the apps hold maps to a v2 row through `v1_aliases`: a library video keeps
//! `path_id(rel)` (so a phone's offline copies still match), a show or season its folder's
//! id, a TorBox file a stable `cloud_…` id (and its old `tb_<torrent>_<file>` id while that
//! upload lasts). A film or episode is shown in the edition the profile played last (else the
//! default), from its best file, with that edition's resume position.

use super::model::{
    Edition, MediaFile, StorageChoice, StorageKind, StorageLocation, Title, TitleKind,
};
use super::store::{
    best_file_of_edition, children_of, editions_of, episodes_of_show, files_of, get_edition,
    get_file, get_title, locations_of, need_title, titles_of_kind,
};
use super::watch::{available_titles, display_edition, watched_titles, Report, WatchState};
use super::{Error, Library, Result};
use crate::json::Value;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashSet;

/// A v1 id and what it names.
#[derive(Clone, Debug, PartialEq)]
pub struct V1Alias {
    pub v1_id: String,
    /// movie, show, season, episode, or legacy (an old TorBox id).
    pub kind: String,
    pub title_id: String,
    pub edition_id: Option<String>,
    pub file_id: Option<String>,
    pub rel_path: Option<String>,
}

/// A v1 id resolved: the title, and for a film or episode id the exact file, its edition
/// and where it is stored.
#[derive(Clone, Debug, PartialEq)]
pub struct V1Resolved {
    pub alias: V1Alias,
    pub title: Title,
    pub edition: Option<Edition>,
    pub file: Option<MediaFile>,
    pub locations: Vec<StorageLocation>,
}

fn get_alias(c: &Connection, v1_id: &str) -> Result<Option<V1Alias>> {
    let mut st = c.prepare_cached(
        "SELECT v1_id, kind, title_id, edition_id, file_id, rel_path FROM v1_aliases \
         WHERE v1_id = ?1",
    )?;
    Ok(st
        .query_row([v1_id], |r| {
            Ok(V1Alias {
                v1_id: r.get(0)?,
                kind: r.get(1)?,
                title_id: r.get(2)?,
                edition_id: r.get(3)?,
                file_id: r.get(4)?,
                rel_path: r.get(5)?,
            })
        })
        .optional()?)
}

fn resolve(c: &Connection, v1_id: &str) -> Result<Option<V1Resolved>> {
    let Some(alias) = get_alias(c, v1_id)? else {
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
    Ok(Some(V1Resolved {
        alias,
        title,
        edition,
        file,
        locations,
    }))
}

/// The v1 id a file is shown under: the first one it was given (so it never changes under
/// a phone's offline copy, even after the file is promoted into the library).
fn file_v1_id(c: &Connection, file_id: &str) -> Result<Option<String>> {
    let mut st = c.prepare_cached(
        "SELECT v1_id FROM v1_aliases WHERE file_id = ?1 AND kind <> 'legacy' \
         ORDER BY rowid LIMIT 1",
    )?;
    Ok(st.query_row([file_id], |r| r.get(0)).optional()?)
}

/// The v1 id a show or season is shown under: its library folder's when it has one.
fn title_v1_id(c: &Connection, title_id: &str) -> Result<String> {
    let mut st = c.prepare_cached(
        "SELECT v1_id FROM v1_aliases WHERE title_id = ?1 AND file_id IS NULL \
         ORDER BY rel_path IS NULL, rowid LIMIT 1",
    )?;
    let id: Option<String> = st.query_row([title_id], |r| r.get(0)).optional()?;
    Ok(id.unwrap_or_else(|| title_id.to_string()))
}

/// What a film or episode is shown as: the edition, its file, where that file is read from,
/// and the v1 id.
struct Pick {
    edition: Edition,
    file: Option<MediaFile>,
    storage: Option<StorageChoice>,
    v1_id: String,
}

fn pick(c: &Connection, profile: Option<&str>, t: &Title) -> Result<Option<Pick>> {
    let Some(edition) = display_edition(c, profile, &t.id)? else {
        return Ok(None);
    };
    let (file, storage) = match best_file_of_edition(c, &edition.id)? {
        Some((f, s)) => (Some(f), Some(s)),
        None => (files_of(c, &edition.id)?.into_iter().next(), None),
    };
    let v1_id = match &file {
        Some(f) => file_v1_id(c, &f.id)?,
        None => None,
    };
    let v1_id = match v1_id {
        Some(id) => id,
        None => title_v1_id(c, &t.id)?,
    };
    Ok(Some(Pick {
        edition,
        file,
        storage,
        v1_id,
    }))
}

/// A specific file (a v1 id asked for by name) shown as its title.
fn pick_file(c: &Connection, v1_id: &str, file: &MediaFile) -> Result<Option<Pick>> {
    let Some(edition) = get_edition(c, &file.edition_id)? else {
        return Ok(None);
    };
    Ok(Some(Pick {
        edition,
        storage: super::store::best_storage(c, &file.id)?,
        file: Some(file.clone()),
        v1_id: v1_id.to_string(),
    }))
}

fn span(start: f64, end: f64) -> Value {
    let mut o = Value::obj();
    o.push("start", start);
    o.push("end", end);
    o
}

/// v1 options: `deep` nests a show's seasons and a season's episodes; `slim` drops the cast
/// and chapters (poster rows and grids).
#[derive(Clone, Copy, Debug, Default)]
struct Shape {
    deep: bool,
    slim: bool,
}

/// A film or episode as a v1 item (the fields and order of `api::item_json`).
fn playable_json(
    c: &Connection,
    profile: Option<&str>,
    t: &Title,
    p: &Pick,
    shape: Shape,
    parent_show: Option<(&str, &Title)>,
) -> Result<Value> {
    let mut v = Value::obj();
    v.push("id", p.v1_id.as_str());
    v.push("type", t.kind.as_str());
    let local = p
        .storage
        .as_ref()
        .is_some_and(|s| s.primary.kind == StorageKind::LocalPermanent);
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
        (Some(show_id), None) => Some((title_v1_id(c, show_id)?, get_title(c, show_id)?)),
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
        if let Some(w) = super::watch::get_state(c, profile, &p.edition.id)? {
            v.push("watch", w.to_wstate().to_json());
        }
    }
    // v2 ids, and TorBox's current ids for apps that still ask for those.
    v.push("title_id", t.id.as_str());
    v.push("edition_id", p.edition.id.as_str());
    if p.edition.label != "Default" {
        v.push("edition", p.edition.label.as_str());
    }
    if let Some(s) = p.storage.as_ref().filter(|_| !local) {
        if let (Some(tid), Some(fid)) = (s.primary.torbox_torrent_id, s.primary.torbox_file_id) {
            v.push("torrent_id", tid);
            v.push("file_id", fid);
        }
    }
    Ok(v)
}

/// A show or season as a v1 item: what the server can play of it, counted and summed.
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
                    .is_some_and(|s| s.primary.kind == StorageKind::LocalPermanent);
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
    let my_v1_id = title_v1_id(c, &t.id)?;
    let mut v = Value::obj();
    v.push("id", my_v1_id.as_str());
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
        (Some(show_id), None) => Some((title_v1_id(c, show_id)?, get_title(c, show_id)?)),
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
                    Some((my_v1_id.as_str(), t)),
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
    /// What a v1 id names: the title, and for a film or episode id its exact file, edition
    /// and storage locations.
    pub fn resolve_v1_id(&self, v1_id: &str) -> Result<Option<V1Resolved>> {
        resolve(&self.lock(), v1_id)
    }

    /// Every v1 id given to a title or its files.
    pub fn v1_aliases_of(&self, title_id: &str) -> Result<Vec<V1Alias>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT v1_id, kind, title_id, edition_id, file_id, rel_path FROM v1_aliases \
             WHERE title_id = ?1 ORDER BY rowid",
        )?;
        let rows = st.query_map([title_id], |r| {
            Ok(V1Alias {
                v1_id: r.get(0)?,
                kind: r.get(1)?,
                title_id: r.get(2)?,
                edition_id: r.get(3)?,
                file_id: r.get(4)?,
                rel_path: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The v1 id a title is shown under.
    pub fn v1_id_of(&self, profile_id: Option<&str>, title_id: &str) -> Result<String> {
        let c = self.lock();
        let t = need_title(&c, title_id)?;
        if t.kind.playable() {
            if let Some(p) = pick(&c, profile_id, &t)? {
                return Ok(p.v1_id);
            }
        }
        title_v1_id(&c, &t.id)
    }

    /// Films the server can play, as v1 grid items (sorted by title).
    pub fn v1_movies(&self, profile_id: Option<&str>) -> Result<Vec<Value>> {
        self.v1_list(profile_id, TitleKind::Movie, None)
    }

    /// Shows with an episode the server can play, as v1 grid items (sorted by title).
    pub fn v1_shows(&self, profile_id: Option<&str>) -> Result<Vec<Value>> {
        self.v1_list(profile_id, TitleKind::Show, None)
    }

    pub(crate) fn v1_list(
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

    /// One v1 item, by v1 id: a film or episode id shows that exact file; a show or season
    /// comes with its seasons or episodes. `None` for an unknown id.
    pub fn v1_item(&self, profile_id: Option<&str>, v1_id: &str) -> Result<Option<Value>> {
        let c = self.lock();
        let Some(r) = resolve(&c, v1_id)? else {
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
                file_v1_id(&c, &f.id)?.unwrap_or_else(|| v1_id.to_string())
            } else {
                v1_id.to_string()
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

    /// Every copy of the film or episode `v1_id` names that the server can play, as v1 items,
    /// the heaviest first. The one asked for says so (`asked`): it may have other ids too.
    pub fn v1_copies(&self, profile_id: Option<&str>, v1_id: &str) -> Result<Vec<Value>> {
        let c = self.lock();
        let Some(r) = resolve(&c, v1_id)? else {
            return Ok(Vec::new());
        };
        let shape = Shape {
            deep: false,
            slim: true,
        };
        let mut copies = Vec::new();
        for e in editions_of(&c, &r.title.id)? {
            for f in files_of(&c, &e.id)? {
                let id = file_v1_id(&c, &f.id)?;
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

    /// Continue Watching as v1 items, newest first.
    pub fn v1_continue_watching(&self, profile_id: &str, limit: usize) -> Result<Vec<Value>> {
        Ok(self
            .v1_continue_watching_at(profile_id, limit)?
            .into_iter()
            .map(|(_, v)| v)
            .collect())
    }

    /// Continue Watching as v1 items with each entry's last activity (unix seconds), newest
    /// first: for merging with another row.
    pub fn v1_continue_watching_at(
        &self,
        profile_id: &str,
        limit: usize,
    ) -> Result<Vec<(f64, Value)>> {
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
            let v1_id = match file.as_ref().map(|f| file_v1_id(&c, &f.id)).transpose()? {
                Some(Some(id)) => id,
                _ => title_v1_id(&c, &t.id)?,
            };
            let p = Pick {
                edition,
                file,
                storage,
                v1_id,
            };
            out.push((
                e.at,
                playable_json(&c, Some(profile_id), &t, &p, shape, None)?,
            ));
        }
        Ok(out)
    }

    /// A v1 position report (`POST /api/v1/progress`): recorded against the edition of the
    /// file the v1 id names, wherever that file is stored. Returns the v1 record after it.
    pub fn report_progress_v1(
        &self,
        profile_id: &str,
        v1_id: &str,
        r: &Report,
    ) -> Result<WatchState> {
        let file_id = {
            let c = self.lock();
            let alias =
                get_alias(&c, v1_id)?.ok_or_else(|| Error::NotFound(format!("v1 id {v1_id}")))?;
            alias
                .file_id
                .ok_or_else(|| Error::Invalid(format!("{v1_id} is not a film or episode")))?
        };
        self.report_file_progress(profile_id, &file_id, r)
    }

    /// Marks v1 items (films, episodes, seasons, shows) finished or not, by hand. A film or
    /// episode id finishes that file's edition; unfinishing clears every edition.
    pub fn set_watched_v1(&self, profile_id: &str, v1_ids: &[&str], watched: bool) -> Result<()> {
        let mut targets = Vec::new();
        {
            let c = self.lock();
            for id in v1_ids {
                let r = resolve(&c, id)?.ok_or_else(|| Error::NotFound(format!("v1 id {id}")))?;
                targets.push((r.title.id, r.edition.map(|e| e.id)));
            }
        }
        for (title, edition) in targets {
            match edition.filter(|_| watched) {
                Some(e) => self.set_watched(profile_id, &[&e], true)?,
                None => self.set_title_watched(profile_id, &title, watched)?,
            }
        }
        Ok(())
    }
}
