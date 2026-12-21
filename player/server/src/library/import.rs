//! Filling the library from its sources: the library folder (`crate::catalog::Catalog`) and
//! the TorBox account (`crate::torbox::Torrent`).
//!
//! Both are idempotent: run them after every scan or listing. A file is found again by its
//! local path and revision, or by `torbox:<infohash>:<file id>:<size>`, so a
//! re-added torrent with a new TorBox id lands on the very same file, edition and watch
//! history. A new file always starts a new edition: files are never folded into an edition on
//! a guess. What a source no longer has is marked unavailable, never deleted, so watch
//! history and the other sources' locations stay.

use super::model::{StorageKind, Title, TitleKind};
use super::store::{
    edition_label, ensure_episode, ensure_season, file_at_local_rel, file_by_identity, find_title,
    get_title, insert_edition, insert_file, insert_title, need_edition, need_title, set_alias,
    update_file_facts, update_timeline, update_title_text, upsert_location, FileFacts,
    LocationUpsert, NewTitle, Timeline,
};
use super::{Library, Result};
use crate::catalog::{Catalog, Item};
use crate::json::JsonExt;
use crate::json::Value;
use crate::names::{ep_parts, guess_release};
use crate::torbox::Torrent;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};

/// TorBox files smaller than this are samples, not films or episodes (as `torbox.rs`).
const MIN_TORBOX_VIDEO_BYTES: u64 = 50 * 1024 * 1024;

impl Item {
    fn tmdb_id(&self) -> Option<i64> {
        self.meta
            .as_ref()
            .map(|m| m.n("tmdb") as i64)
            .filter(|&t| t > 0)
    }

    fn find_or_insert(&self, c: &Connection) -> Result<Title> {
        if let Some(t) = find_title(c, self.kind, &self.title, self.year, self.tmdb_id())? {
            return Ok(t);
        }
        let mut title = NewTitle::new(self.kind, &self.title, self.year);
        title.tmdb_id = self.tmdb_id();
        title.metadata = self.meta.clone();
        title.added_at = self.added;
        insert_title(c, &title)
    }

    fn timeline(&self) -> Timeline {
        timeline_of(self.info.as_ref(), self.intro, self.credits)
    }
}

fn timeline_of(
    info: Option<&Value>,
    intro: Option<(f64, f64)>,
    credits: Option<(f64, f64)>,
) -> Timeline {
    Timeline {
        duration_ms: duration_ms(info),
        chapters: info
            .and_then(|i| i.get("chapters"))
            .filter(|c| !c.arr().is_empty())
            .cloned(),
        intro,
        credits,
    }
}

/// `MInfo`'s `dur` (seconds) in milliseconds.
fn duration_ms(info: Option<&Value>) -> Option<i64> {
    info.map(|i| i.n("dur"))
        .filter(|&d| d > 0.0)
        .map(|d| (d * 1000.0).round() as i64)
}

/// What is known about a TorBox file beyond its name: TMDB's match, probed details.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TitleHint {
    /// The film's or show's clean name.
    pub title: Option<String>,
    pub year: i32,
    pub tmdb_id: Option<i64>,
    /// TMDB's text and artwork (`TMeta`).
    pub metadata: Option<Value>,
    /// Probed picture and sound details (`MInfo`).
    pub mediainfo: Option<Value>,
}

/// What a sync did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub titles_created: usize,
    pub editions_created: usize,
    pub files_created: usize,
    /// Files the source listed (new or known).
    pub files_seen: usize,
    /// Locations of this source no longer listed, now unavailable.
    pub marked_unavailable: usize,
    /// Videos that couldn't be placed (no infohash, no size, no episode number…).
    pub skipped: usize,
}

fn count(c: &Connection, table: &str) -> Result<usize> {
    let n: i64 = c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
    Ok(n as usize)
}

/// Marks this kind's available locations not in `seen` unavailable.
fn mark_missing(c: &Connection, kind: StorageKind, seen: &HashSet<String>) -> Result<usize> {
    let ids: Vec<(i64, String)> = {
        let mut st = c.prepare(
            "SELECT id, file_id FROM storage_locations WHERE kind = ?1 AND available = 1",
        )?;
        let rows = st.query_map([kind.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut n = 0;
    for (id, file) in ids {
        if !seen.contains(&file) {
            c.execute(
                "UPDATE storage_locations SET available = 0, updated_at = ?2 WHERE id = ?1",
                params![id, super::now_secs()],
            )?;
            n += 1;
        }
    }
    Ok(n)
}

/// The title a v1 id was given to.
fn aliased_title(c: &Connection, v1_id: &str) -> Result<Option<Title>> {
    let id: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
        "SELECT title_id FROM v1_aliases WHERE v1_id = ?1",
        [v1_id],
        |r| r.get(0),
    ))?;
    match id {
        Some(id) => get_title(c, &id),
        None => Ok(None),
    }
}

/// A file's edition's title.
fn title_of_file(c: &Connection, edition_id: &str) -> Result<Title> {
    let e = need_edition(c, edition_id)?;
    need_title(c, &e.title_id)
}

fn files_in_edition(c: &Connection, edition_id: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COUNT(*) FROM files WHERE edition_id = ?1",
        [edition_id],
        |r| r.get(0),
    )?)
}

/// The id a cloud-only title or file is known by in v1: stable, and never a library path id
/// (those are 12 bare hex digits).
pub(super) fn cloud_v1_id(seed: &str) -> String {
    let h = crate::hash::sha1(seed.as_bytes());
    format!("cloud_{}", crate::hash::hex(&h[..6]))
}

impl Library {
    /// Borrow catalog rows in parent-first order. Gather filesystem facts before
    /// locking SQLite, including inode changes with identical timestamps and sizes.
    pub fn sync_local_catalog(&self, cat: &Catalog) -> Result<SyncReport> {
        let mut entries = Vec::with_capacity(cat.len());
        for &i in &cat.movies {
            entries.push((cat.item(i), None));
        }
        for &i in &cat.shows {
            let show = cat.item(i);
            entries.push((show, None));
            for &n in &show.seasons {
                let season = cat.item(n);
                entries.push((season, Some(show)));
                entries.extend(season.eps.iter().map(|&ep| (cat.item(ep), Some(season))));
            }
        }
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(item, parent)| {
                #[cfg(unix)]
                let revision = item.file.as_ref().and_then(|p| p.metadata().ok()).map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    format!("{}:{}:{}:{}", m.dev(), m.ino(), m.mtime(), m.mtime_nsec())
                });
                #[cfg(not(unix))]
                let revision: Option<String> = None;
                (item, parent, revision)
            })
            .collect();
        let mut c = self.lock();
        let tx = c.transaction()?;
        let before = (
            count(&tx, "titles")?,
            count(&tx, "editions")?,
            count(&tx, "files")?,
        );
        let mut report = SyncReport::default();
        let mut seen: HashSet<String> = HashSet::new();
        let mut parents: HashMap<String, Title> = HashMap::new();
        for (en, parent, revision) in entries {
            match en.kind {
                TitleKind::Show => {
                    let t = match aliased_title(&tx, &en.id)? {
                        Some(t) => t,
                        None => en.find_or_insert(&tx)?,
                    };
                    update_title_text(
                        &tx,
                        &t.id,
                        &en.title,
                        en.year,
                        en.tmdb_id(),
                        en.meta.as_ref(),
                    )?;
                    set_alias(&tx, &en.id, &t.id, None, "show", Some(en.folder()))?;
                    parents.insert(en.id.clone(), t);
                }
                TitleKind::Season => {
                    let Some(show) = parents.get(&en.show_id).cloned() else {
                        report.skipped += 1;
                        continue;
                    };
                    let t = match aliased_title(&tx, &en.id)? {
                        Some(t) if t.kind == TitleKind::Season => t,
                        _ => ensure_season(&tx, &show, en.season)?,
                    };
                    if en.meta.is_some() {
                        update_title_text(&tx, &t.id, &t.title, t.year, None, en.meta.as_ref())?;
                    }
                    set_alias(
                        &tx,
                        &en.id,
                        &t.id,
                        None,
                        "season",
                        Some(&format!(
                            "{}#s{}",
                            parent.expect("season has show").folder(),
                            en.season
                        )),
                    )?;
                    parents.insert(en.id.clone(), t);
                }
                TitleKind::Movie | TitleKind::Episode => {
                    if en.rel.is_empty() {
                        report.skipped += 1;
                        continue;
                    }
                    report.files_seen += 1;
                    let mut identity = format!("local:{}", en.rel);
                    let mut known = match file_at_local_rel(&tx, &en.rel)? {
                        Some(id) => super::store::get_file(&tx, &id)?,
                        None => file_by_identity(&tx, &identity)?,
                    };
                    // Keep the path alias, but never reuse a different encode's
                    // timeline, strip, or cloud location.
                    if let Some(old) = &known {
                        let prior = old.manifest.as_ref().map(|m| m.s("revision")).unwrap_or("");
                        let changed = old.size_bytes != en.size
                            || match &revision {
                                Some(now) if !prior.is_empty() => now != prior,
                                _ => {
                                    old.identity_key.starts_with("local")
                                        && en.added > 0
                                        && en.added != old.added_at
                                }
                            };
                        if changed {
                            tx.execute("DELETE FROM storage_locations WHERE kind='local_permanent' AND file_id=?1",[&old.id])?;
                            identity = format!(
                                "local-revision:{}:{}:{}:{}",
                                en.size,
                                en.added,
                                revision.as_deref().unwrap_or(""),
                                en.rel
                            );
                            known = file_by_identity(&tx, &identity)?;
                        }
                    }
                    let title = match &known {
                        Some(f) => title_of_file(&tx, &f.edition_id)?,
                        None if en.kind == TitleKind::Movie => en.find_or_insert(&tx)?,
                        None => {
                            let Some(season) = parents
                                .get(&parent.expect("episode has season").id)
                                .cloned()
                            else {
                                report.skipped += 1;
                                continue;
                            };
                            ensure_episode(&tx, &season, en.episode, &en.title)?
                        }
                    };
                    update_title_text(
                        &tx,
                        &title.id,
                        &en.title,
                        en.year,
                        en.tmdb_id(),
                        en.meta.as_ref(),
                    )?;
                    let manifest = (revision.is_some() || !en.subs.is_empty()).then(|| {
                        let mut m = Value::obj();
                        if let Some(stamp) = &revision {
                            m.push("revision", stamp.as_str());
                        }
                        let subs: Vec<_> = en
                            .subs
                            .iter()
                            .map(|sub| {
                                let mut row = crate::json::to_value(sub);
                                row.push("file", sub.file.to_string_lossy().as_ref());
                                row
                            })
                            .collect();
                        m.push("subs", subs);
                        m
                    });
                    let facts = FileFacts {
                        filename: en.rel.rsplit('/').next().unwrap_or(&en.rel).to_string(),
                        size_bytes: en.size,
                        duration_ms: duration_ms(en.info.as_ref()),
                        mediainfo: en.info.clone(),
                        manifest,
                        added_at: en.added,
                    };
                    let timeline = en.timeline();
                    let file = match known {
                        Some(f) => {
                            update_file_facts(&tx, &f.id, &facts)?;
                            let only = files_in_edition(&tx, &f.edition_id)? == 1;
                            update_timeline(&tx, &f.edition_id, &timeline, only)?;
                            f
                        }
                        None => {
                            let label = edition_label(&facts.filename);
                            let e = insert_edition(&tx, &title.id, &label, &identity, &timeline)?;
                            insert_file(&tx, &e.id, &identity, &facts)?
                        }
                    };
                    let loc = LocationUpsert {
                        local_path: Some(
                            en.file
                                .as_deref()
                                .and_then(|p| p.to_str())
                                .unwrap_or_default()
                                .to_owned(),
                        ),
                        rel_path: Some(en.rel.clone()),
                        available: true,
                        ..LocationUpsert::default()
                    };
                    upsert_location(&tx, &file.id, StorageKind::LocalPermanent, &loc)?;
                    set_alias(
                        &tx,
                        &en.id,
                        &title.id,
                        Some((&file.id, &file.edition_id)),
                        en.kind.as_str(),
                        Some(&en.rel),
                    )?;
                    seen.insert(file.id);
                }
            }
        }
        report.marked_unavailable = mark_missing(&tx, StorageKind::LocalPermanent, &seen)?;
        report.titles_created = count(&tx, "titles")? - before.0;
        report.editions_created = count(&tx, "editions")? - before.1;
        report.files_created = count(&tx, "files")? - before.2;
        tx.commit()?;
        Ok(report)
    }

    /// Records the TorBox account's videos: each file as `torbox:<infohash>:<file id>:<size>`
    /// with a `TorBoxRemote` location holding the torrent's current TorBox id. Films and
    /// episodes (season packs too) are told apart by their names; `hints`, keyed by identity
    /// key, lower-case infohash or `tb_<torrent>_<file>`, give TMDB's match and probed
    /// details. Files no longer listed become unavailable; a torrent added again finds its
    /// old file, edition and watch history.
    pub fn sync_torbox_torrents(
        &self,
        torrents: &[Torrent],
        hints: &HashMap<String, TitleHint>,
    ) -> Result<SyncReport> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let before = (
            count(&tx, "titles")?,
            count(&tx, "editions")?,
            count(&tx, "files")?,
        );
        let mut report = SyncReport::default();
        let mut seen: HashSet<String> = HashSet::new();
        for t in torrents {
            let hash = t.hash.trim().to_ascii_lowercase();
            let pack = guess_release(&t.name);
            for f in &t.files {
                if !f.is_video || f.size < MIN_TORBOX_VIDEO_BYTES {
                    continue;
                }
                if hash.is_empty() {
                    report.skipped += 1;
                    continue;
                }
                report.files_seen += 1;
                let identity = format!("torbox:{hash}:{}:{}", f.id, f.size);
                let legacy = format!("tb_{}_{}", t.id, f.id);
                let hint = hints
                    .get(&identity)
                    .or_else(|| hints.get(&hash))
                    .or_else(|| hints.get(&legacy));
                let raw = if f.short_name.is_empty() {
                    t.name.as_str()
                } else {
                    f.short_name.as_str()
                };
                let facts = FileFacts {
                    filename: raw.to_string(),
                    size_bytes: f.size as i64,
                    duration_ms: duration_ms(hint.and_then(|h| h.mediainfo.as_ref())),
                    mediainfo: hint.and_then(|h| h.mediainfo.clone()),
                    manifest: None,
                    added_at: 0,
                };
                let (file, title) = match file_by_identity(&tx, &identity)? {
                    Some(file) => {
                        update_file_facts(&tx, &file.id, &facts)?;
                        let title = title_of_file(&tx, &file.edition_id)?;
                        (file, title)
                    }
                    None => {
                        let Some(title) = place_torbox_file(&tx, raw, &pack, hint)? else {
                            report.skipped += 1;
                            continue;
                        };
                        let timeline =
                            timeline_of(hint.and_then(|h| h.mediainfo.as_ref()), None, None);
                        // Reuse an empty watched edition (left behind when a previous copy was
                        // deleted) so watch progress and history restore automatically.
                        let reused: Option<String> = tx
                            .query_row(
                                "SELECT e.id FROM editions e
                                 WHERE e.title_id = ?1
                                   AND NOT EXISTS (SELECT 1 FROM files f WHERE f.edition_id = e.id)
                                 ORDER BY e.is_default DESC, e.rowid ASC LIMIT 1",
                                [&title.id],
                                |r| r.get(0),
                            )
                            .ok();
                        let eid = match reused {
                            Some(id) => {
                                tx.execute(
                                    "UPDATE editions SET label = ?1, duration_ms = COALESCE(?2, duration_ms) WHERE id = ?3",
                                    params![edition_label(raw), timeline.duration_ms, id],
                                )?;
                                id
                            }
                            None => {
                                insert_edition(
                                    &tx,
                                    &title.id,
                                    &edition_label(raw),
                                    &identity,
                                    &timeline,
                                )?
                                .id
                            }
                        };
                        (insert_file(&tx, &eid, &identity, &facts)?, title)
                    }
                };
                if let Some(h) = hint {
                    fill_title_meta(&tx, &title, h)?;
                }
                let loc = LocationUpsert {
                    infohash: Some(hash.clone()),
                    torbox_torrent_id: Some(t.id as i64),
                    torbox_file_id: Some(f.id as i64),
                    available: t.ready,
                    ..LocationUpsert::default()
                };
                upsert_location(&tx, &file.id, StorageKind::TorBoxRemote, &loc)?;
                let pair = Some((file.id.as_str(), file.edition_id.as_str()));
                set_alias(
                    &tx,
                    &cloud_v1_id(&identity),
                    &title.id,
                    pair,
                    title.kind.as_str(),
                    None,
                )?;
                set_alias(&tx, &legacy, &title.id, pair, "legacy", None)?;
                if title.kind == TitleKind::Episode {
                    for id in [&title.parent_id, &title.show_id].into_iter().flatten() {
                        if let Some(p) = get_title(&tx, id)? {
                            let seed = format!("{}:{}", p.kind.as_str(), p.id);
                            set_alias(
                                &tx,
                                &cloud_v1_id(&seed),
                                &p.id,
                                None,
                                p.kind.as_str(),
                                None,
                            )?;
                        }
                    }
                }
                if t.ready {
                    seen.insert(file.id);
                }
            }
        }
        report.marked_unavailable = mark_missing(&tx, StorageKind::TorBoxRemote, &seen)?;
        report.titles_created = count(&tx, "titles")? - before.0;
        report.editions_created = count(&tx, "editions")? - before.1;
        report.files_created = count(&tx, "files")? - before.2;
        tx.commit()?;
        Ok(report)
    }
}

/// The film or episode a new TorBox file belongs to, made if needed. `None` for a video in a
/// season pack whose episode can't be read.
fn place_torbox_file(
    c: &Connection,
    raw: &str,
    pack: &crate::names::Release,
    hint: Option<&TitleHint>,
) -> Result<Option<Title>> {
    let g = guess_release(raw);
    let hint_title = hint
        .and_then(|h| h.title.as_deref())
        .filter(|t| !t.trim().is_empty());
    let hint_year = hint.map_or(0, |h| h.year);
    let tmdb = hint.and_then(|h| h.tmdb_id).filter(|&t| t > 0);
    let meta = hint.and_then(|h| h.metadata.clone());
    // (season, episode) when the file is an episode.
    let episode = if g.show && g.episode > 0 {
        Some((g.season, g.episode))
    } else if pack.show {
        let stem = raw.rfind('.').map_or(raw, |i| &raw[..i]);
        match ep_parts(stem) {
            (s, e, named) if e > 0 => Some((if named || s > 0 { s } else { pack.season }, e)),
            _ => return Ok(None),
        }
    } else {
        None
    };
    let Some((season, ep)) = episode else {
        let name = hint_title.map(str::to_string).unwrap_or_else(|| {
            if g.title.is_empty() {
                raw.to_string()
            } else {
                g.title.clone()
            }
        });
        let year = if hint_year > 0 { hint_year } else { g.year };
        if let Some(t) = find_title(c, TitleKind::Movie, &name, year, tmdb)? {
            return Ok(Some(t));
        }
        let mut nt = NewTitle::new(TitleKind::Movie, &name, year);
        nt.tmdb_id = tmdb;
        nt.metadata = meta;
        return Ok(Some(insert_title(c, &nt)?));
    };
    let show_name = hint_title
        .map(str::to_string)
        .or_else(|| (pack.show && !pack.title.is_empty()).then(|| pack.title.clone()))
        .unwrap_or_else(|| g.title.clone());
    if show_name.is_empty() {
        return Ok(None);
    }
    let year = if hint_year > 0 {
        hint_year
    } else if pack.show && pack.year > 0 {
        pack.year
    } else {
        g.year
    };
    let show = match find_title(c, TitleKind::Show, &show_name, year, tmdb)? {
        Some(t) => t,
        None => {
            let mut nt = NewTitle::new(TitleKind::Show, &show_name, year);
            nt.tmdb_id = tmdb;
            nt.metadata = meta;
            insert_title(c, &nt)?
        }
    };
    let season = ensure_season(c, &show, season)?;
    Ok(Some(ensure_episode(
        c,
        &season,
        ep,
        &format!("Episode {ep}"),
    )?))
}

/// TMDB's id and text for a title (a film, or an episode's show) that doesn't have them yet.
fn fill_title_meta(c: &Connection, title: &Title, h: &TitleHint) -> Result<()> {
    let target = match (title.kind, &title.show_id) {
        (TitleKind::Episode, Some(show)) => show.clone(),
        _ => title.id.clone(),
    };
    c.execute(
        "UPDATE titles SET tmdb_id = COALESCE(tmdb_id, ?2),
             metadata_json = COALESCE(metadata_json, ?3),
             updated_at = ?4
         WHERE id = ?1 AND ((tmdb_id IS NULL AND ?2 IS NOT NULL)
             OR (metadata_json IS NULL AND ?3 IS NOT NULL))",
        params![
            target,
            h.tmdb_id.filter(|&t| t > 0),
            h.metadata.as_ref().map(Value::to_json),
            super::now_secs(),
        ],
    )?;
    Ok(())
}
