//! Filling the library from its sources: the library folder (`folder::Catalog`) and the TorBox
//! account (`Torrent`).
//!
//! Both may run as often as they like. A file is found again by its local path and revision, or
//! by `torbox:<infohash>:<file id>:<size>`, so a re-added torrent with a new TorBox id lands on
//! the very same file, edition and watch history. A new file always starts a new edition:
//! files are never folded into an edition on a guess. What a source no longer has is marked
//! unavailable, never deleted, so watch history and the other sources' locations stay.

use super::model::{MediaFile, StorageKind, Title, TitleKind};
use super::store::{
    edition_label, ensure_episode, ensure_season, file_at_local_rel, file_by_identity, find_title,
    get_file, get_title, insert_edition, insert_file, insert_title, need_edition, need_title,
    set_alias, update_file_facts, update_timeline, update_title_text, upsert_location, FileFacts,
    LocationUpsert, NewTitle, Timeline,
};
use super::{Library, Result};
use crate::library::folder::{Catalog, Item};
use crate::library::names::{ep_parts, guess_release, Release};
use crate::torbox::{Torrent, TorrentFile};
use rusqlite::{params, Connection, OptionalExtension};
use shared::json::Value;
use std::collections::{HashMap, HashSet};

/// TorBox files smaller than this are samples, not films or episodes.
const MIN_TORBOX_VIDEO_BYTES: u64 = 50 * 1024 * 1024;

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

impl Library {
    /// Brings the library folder's films and shows into the library, each video with the id it
    /// has there.
    pub fn sync_local_catalog(&self, cat: &Catalog) -> Result<SyncReport> {
        // Looked up before the database is locked.
        let revisions: Vec<Option<String>> = cat.items().iter().map(revision).collect();
        self.gather(StorageKind::LocalPermanent, |g| {
            for &film in &cat.movies {
                g.local_video(cat.item(film), None, revisions[film].as_deref())?;
            }
            for &show in &cat.shows {
                let item = cat.item(show);
                let show = g.local_show(item)?;
                for &season in &item.seasons {
                    let folder = item.folder();
                    let item = cat.item(season);
                    let season = g.local_season(&show, folder, item)?;
                    for &ep in &item.eps {
                        let revision = revisions[ep].as_deref();
                        g.local_video(cat.item(ep), Some(&season), revision)?;
                    }
                }
            }
            Ok(())
        })
    }

    /// Records the TorBox account's videos. Films and episodes (season packs too) are told
    /// apart by their names. `hints` are kept by identity key, lower-case infohash or
    /// `tb_<torrent>_<file>`.
    pub fn sync_torbox_torrents(
        &self,
        torrents: &[Torrent],
        hints: &HashMap<String, TitleHint>,
    ) -> Result<SyncReport> {
        self.gather(StorageKind::TorBoxRemote, |g| {
            for t in torrents {
                let pack = guess_release(&t.name);
                let videos = t.files.iter().filter(|f| f.is_video);
                for f in videos.filter(|f| f.size >= MIN_TORBOX_VIDEO_BYTES) {
                    g.torbox_video(t, &pack, f, hints)?;
                }
            }
            Ok(())
        })
    }

    /// Lets `fill` record all that a source has. What was stored there and isn't listed any
    /// more becomes unavailable.
    fn gather(
        &self,
        source: StorageKind,
        fill: impl FnOnce(&mut Gathering) -> Result<()>,
    ) -> Result<SyncReport> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let counts = || -> Result<[usize; 3]> {
            Ok([
                count(&tx, "titles")?,
                count(&tx, "editions")?,
                count(&tx, "files")?,
            ])
        };
        let before = counts()?;
        let mut g = Gathering {
            c: &tx,
            seen: HashSet::new(),
            report: SyncReport::default(),
        };
        fill(&mut g)?;
        let mut report = g.report;
        report.marked_unavailable = mark_missing(&tx, source, &g.seen)?;
        // What can be played again is back on the manager's list.
        tx.execute(
            "UPDATE titles SET forgotten = 0 WHERE forgotten = 1 AND EXISTS (
                 SELECT 1 FROM storage_locations l
                   JOIN files f ON f.id = l.file_id
                   JOIN editions e ON e.id = f.edition_id
                   JOIN titles t ON t.id = e.title_id
                 WHERE l.available = 1 AND l.kind IN ('local_permanent', 'torbox_remote')
                   AND titles.id IN (t.id, t.show_id))",
            [],
        )?;
        let after = counts()?;
        report.titles_created = after[0] - before[0];
        report.editions_created = after[1] - before[1];
        report.files_created = after[2] - before[2];
        tx.commit()?;
        Ok(report)
    }
}

struct Gathering<'a> {
    c: &'a Connection,
    /// Files that can be read from this source now.
    seen: HashSet<String>,
    report: SyncReport,
}

impl Gathering<'_> {
    fn local_show(&self, it: &Item) -> Result<Title> {
        let title = match aliased_title(self.c, &it.id)? {
            Some(t) => t,
            None => find_or_add(self.c, local_title(TitleKind::Show, it))?,
        };
        self.describe(&title, it)?;
        self.name(&it.id, &title, None, Some(it.folder()))?;
        Ok(title)
    }

    fn local_season(&self, show: &Title, folder: &str, it: &Item) -> Result<Title> {
        let title = match aliased_title(self.c, &it.id)? {
            Some(t) if t.kind == TitleKind::Season => t,
            _ => ensure_season(self.c, show, it.season)?,
        };
        if let Some(meta) = &it.meta {
            update_title_text(
                self.c,
                &title.id,
                &title.title,
                title.year,
                None,
                Some(meta),
            )?;
        }
        // What its id is the `path_id` of.
        let rel = format!("{folder}#s{}", it.season);
        self.name(&it.id, &title, None, Some(&rel))?;
        Ok(title)
    }

    /// A film, or an episode of `season`.
    fn local_video(
        &mut self,
        it: &Item,
        season: Option<&Title>,
        revision: Option<&str>,
    ) -> Result<()> {
        let c = self.c;
        self.report.files_seen += 1;
        let (known, identity) = known_local_file(c, it, revision)?;
        let title = match (&known, season) {
            (Some(f), _) => title_of_file(c, f)?,
            (None, Some(season)) => ensure_episode(c, season, it.episode, &it.title)?,
            (None, None) => find_or_add(c, local_title(TitleKind::Movie, it))?,
        };
        self.describe(&title, it)?;
        let facts = FileFacts {
            filename: it.rel.rsplit('/').next().unwrap_or(&it.rel).to_string(),
            size_bytes: it.size,
            duration_ms: duration_ms(it.info.as_ref()),
            mediainfo: it.info.clone(),
            manifest: local_manifest(it, revision),
            added_at: it.added,
        };
        let timeline = Timeline {
            intro: it.intro,
            credits: it.credits,
            ..timeline_of(it.info.as_ref())
        };
        let file = match known {
            Some(f) => {
                update_file_facts(c, &f.id, &facts)?;
                let only = files_in_edition(c, &f.edition_id)? == 1;
                update_timeline(c, &f.edition_id, &timeline, only)?;
                f
            }
            None => {
                let label = edition_label(&facts.filename);
                let e = insert_edition(c, &title.id, &label, &identity, &timeline)?;
                insert_file(c, &e.id, &identity, &facts)?
            }
        };
        let path = it.file.as_ref().and_then(|p| p.to_str());
        let place = LocationUpsert {
            local_path: Some(path.unwrap_or_default().to_string()),
            rel_path: Some(it.rel.clone()),
            available: true,
            ..LocationUpsert::default()
        };
        upsert_location(c, &file.id, StorageKind::LocalPermanent, &place)?;
        self.name(&it.id, &title, Some(&file), Some(&it.rel))?;
        self.seen.insert(file.id);
        Ok(())
    }

    fn torbox_video(
        &mut self,
        t: &Torrent,
        pack: &Release,
        f: &TorrentFile,
        hints: &HashMap<String, TitleHint>,
    ) -> Result<()> {
        let c = self.c;
        let hash = t.hash.trim().to_ascii_lowercase();
        if hash.is_empty() {
            self.report.skipped += 1;
            return Ok(());
        }
        self.report.files_seen += 1;
        let identity = format!("torbox:{hash}:{}:{}", f.id, f.size);
        let old_id = format!("tb_{}_{}", t.id, f.id);
        let known_by = [&identity, &hash, &old_id];
        let hint = known_by.into_iter().find_map(|key| hints.get(key));
        let name = match f.short_name.as_str() {
            "" => &t.name,
            name => name,
        };
        let info = hint.and_then(|h| h.mediainfo.as_ref());
        let facts = FileFacts {
            filename: name.to_string(),
            size_bytes: f.size as i64,
            duration_ms: duration_ms(info),
            mediainfo: info.cloned(),
            manifest: None,
            added_at: 0,
        };
        let (file, title) = match file_by_identity(c, &identity)? {
            Some(file) => {
                update_file_facts(c, &file.id, &facts)?;
                let title = title_of_file(c, &file)?;
                (file, title)
            }
            None => {
                let Some(title) = place_torbox_file(c, name, pack, hint)? else {
                    self.report.skipped += 1;
                    return Ok(());
                };
                let edition = edition_for(c, &title, name, &identity, &timeline_of(info))?;
                (insert_file(c, &edition, &identity, &facts)?, title)
            }
        };
        if let Some(h) = hint {
            fill_title_meta(c, &title, h)?;
        }
        let place = LocationUpsert {
            infohash: Some(hash),
            torbox_torrent_id: Some(t.id as i64),
            torbox_file_id: Some(f.id as i64),
            available: t.ready,
            ..LocationUpsert::default()
        };
        upsert_location(c, &file.id, StorageKind::TorBoxRemote, &place)?;
        self.name(&cloud_app_id(&identity), &title, Some(&file), None)?;
        let of = Some((file.id.as_str(), file.edition_id.as_str()));
        set_alias(c, &old_id, &title.id, of, "legacy", None)?;
        if title.kind == TitleKind::Episode {
            for id in [&title.parent_id, &title.show_id].into_iter().flatten() {
                let group = need_title(c, id)?;
                let seed = format!("{}:{}", group.kind.as_str(), group.id);
                self.name(&cloud_app_id(&seed), &group, None, None)?;
            }
        }
        if t.ready {
            self.seen.insert(file.id);
        }
        Ok(())
    }

    /// The title's own words and TMDB's, as the folder has them now.
    fn describe(&self, title: &Title, it: &Item) -> Result<()> {
        let (tmdb, meta) = (tmdb_id(it), it.meta.as_ref());
        update_title_text(self.c, &title.id, &it.title, it.year, tmdb, meta)
    }

    /// The id the apps know a title, or one file of it, by.
    fn name(
        &self,
        app_id: &str,
        title: &Title,
        file: Option<&MediaFile>,
        rel: Option<&str>,
    ) -> Result<()> {
        let file = file.map(|f| (f.id.as_str(), f.edition_id.as_str()));
        set_alias(self.c, app_id, &title.id, file, title.kind.as_str(), rel)
    }
}

// What the folder says of a title.

fn tmdb_id(it: &Item) -> Option<i64> {
    let id = it.meta.as_ref().map(|m| m.n("tmdb") as i64);
    id.filter(|&id| id > 0)
}

fn local_title(kind: TitleKind, it: &Item) -> NewTitle {
    NewTitle {
        tmdb_id: tmdb_id(it),
        metadata: it.meta.clone(),
        added_at: it.added,
        ..NewTitle::new(kind, &it.title, it.year)
    }
}

/// Tells a video from another that took its place: that one may have the same size and time.
fn revision(it: &Item) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = it.file.as_ref()?.metadata().ok()?;
        let (dev, ino) = (m.dev(), m.ino());
        Some(format!("{dev}:{ino}:{}:{}", m.mtime(), m.mtime_nsec()))
    }
    #[cfg(not(unix))]
    None
}

/// The revision, and the subtitles beside the video: `{lang, label, mime, forced, file}`.
fn local_manifest(it: &Item, revision: Option<&str>) -> Option<Value> {
    if revision.is_none() && it.subs.is_empty() {
        return None;
    }
    let mut m = Value::obj();
    if let Some(revision) = revision {
        m.push("revision", revision);
    }
    let sub = |s: &crate::library::folder::Sub| {
        let mut o = Value::obj();
        if !s.lang.is_empty() {
            o.push("lang", s.lang.as_str());
        }
        o.push("label", s.label.as_str());
        o.push("mime", s.mime);
        if s.forced {
            o.push("forced", true);
        }
        o.push("file", s.file.to_string_lossy().as_ref());
        o
    };
    m.push("subs", it.subs.iter().map(sub).collect::<Vec<_>>());
    Some(m)
}

/// The file the library has for this video, if any, and the identity a new one gets. Another
/// video at the same path is a new file: it mustn't get the old one's timeline, scrub pictures
/// or TorBox copy.
fn known_local_file(
    c: &Connection,
    it: &Item,
    revision: Option<&str>,
) -> Result<(Option<MediaFile>, String)> {
    let identity = format!("local:{}", it.rel);
    let known = match file_at_local_rel(c, &it.rel)? {
        Some(id) => get_file(c, &id)?,
        None => file_by_identity(c, &identity)?,
    };
    let Some(old) = known else {
        return Ok((None, identity));
    };
    let before = old.manifest.as_ref().map_or("", |m| m.s("revision"));
    let replaced = old.size_bytes != it.size
        || match revision {
            Some(now) if !before.is_empty() => now != before,
            _ => old.identity_key.starts_with("local") && it.added > 0 && it.added != old.added_at,
        };
    if !replaced {
        return Ok((Some(old), identity));
    }
    c.execute(
        "DELETE FROM storage_locations WHERE kind = 'local_permanent' AND file_id = ?1",
        [&old.id],
    )?;
    let revision = revision.unwrap_or("");
    let identity = format!(
        "local-revision:{}:{}:{revision}:{}",
        it.size, it.added, it.rel
    );
    Ok((file_by_identity(c, &identity)?, identity))
}

// What the library already has.

fn find_or_add(c: &Connection, t: NewTitle) -> Result<Title> {
    match find_title(c, t.kind, &t.title, t.year, t.tmdb_id)? {
        Some(known) => Ok(known),
        None => insert_title(c, &t),
    }
}

/// The title an id was given to.
fn aliased_title(c: &Connection, app_id: &str) -> Result<Option<Title>> {
    let id: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
        "SELECT title_id FROM v1_aliases WHERE v1_id = ?1",
        [app_id],
        |r| r.get(0),
    ))?;
    match id {
        Some(id) => get_title(c, &id),
        None => Ok(None),
    }
}

fn title_of_file(c: &Connection, file: &MediaFile) -> Result<Title> {
    need_title(c, &need_edition(c, &file.edition_id)?.title_id)
}

fn files_in_edition(c: &Connection, edition_id: &str) -> Result<i64> {
    let count = "SELECT COUNT(*) FROM files WHERE edition_id = ?1";
    Ok(c.query_row(count, [edition_id], |r| r.get(0))?)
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
                params![id, crate::unix_now()],
            )?;
            n += 1;
        }
    }
    Ok(n)
}

fn timeline_of(info: Option<&Value>) -> Timeline {
    let chapters = info.and_then(|i| i.get("chapters"));
    Timeline {
        duration_ms: duration_ms(info),
        chapters: chapters.filter(|c| !c.arr().is_empty()).cloned(),
        ..Timeline::default()
    }
}

/// `MInfo`'s `dur` (seconds) in milliseconds.
fn duration_ms(info: Option<&Value>) -> Option<i64> {
    let seconds = info.map(|i| i.n("dur")).filter(|&d| d > 0.0)?;
    Some((seconds * 1000.0).round() as i64)
}

// What only TorBox files need.

/// The id a cloud-only title or file is known by to the apps: stable, and never a library path id
/// (those are 12 bare hex digits).
pub(super) fn cloud_app_id(seed: &str) -> String {
    let h = crate::hash::sha1(seed.as_bytes());
    format!("cloud_{}", crate::hash::hex(&h[..6]))
}

/// An edition for a new TorBox file: one whose last copy was deleted, so that its watch history
/// comes back, else a new one.
fn edition_for(
    c: &Connection,
    title: &Title,
    name: &str,
    identity: &str,
    timeline: &Timeline,
) -> Result<String> {
    let label = edition_label(name);
    let empty: Option<String> = c
        .query_row(
            "SELECT e.id FROM editions e
             WHERE e.title_id = ?1
               AND NOT EXISTS (SELECT 1 FROM files f WHERE f.edition_id = e.id)
             ORDER BY e.is_default DESC, e.rowid ASC LIMIT 1",
            [&title.id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = empty else {
        return Ok(insert_edition(c, &title.id, &label, identity, timeline)?.id);
    };
    c.execute(
        "UPDATE editions SET label = ?1, duration_ms = COALESCE(?2, duration_ms) WHERE id = ?3",
        params![label, timeline.duration_ms, id],
    )?;
    Ok(id)
}

/// The film or episode a new TorBox file belongs to, made if needed. `None` for a video in a
/// season pack whose episode can't be read.
fn place_torbox_file(
    c: &Connection,
    file_name: &str,
    pack: &Release,
    hint: Option<&TitleHint>,
) -> Result<Option<Title>> {
    let unknown = TitleHint::default();
    let hint = hint.unwrap_or(&unknown);
    let named = guess_release(file_name);
    let new = |kind, name: &str, year: i32| NewTitle {
        tmdb_id: hint.tmdb_id.filter(|&id| id > 0),
        metadata: hint.metadata.clone(),
        ..NewTitle::new(kind, name, year)
    };
    let first_name = |of: &[&str]| {
        let hinted = hint.title.as_deref().unwrap_or("");
        let mut names = std::iter::once(hinted).chain(of.iter().copied());
        let real = names.find(|n| !n.trim().is_empty());
        real.unwrap_or("").to_string()
    };
    let first_year = |of: &[i32]| {
        let mut years = std::iter::once(hint.year).chain(of.iter().copied());
        years.find(|&y| y > 0).unwrap_or(0)
    };
    let (season, episode) = if named.show && named.episode > 0 {
        (named.season, named.episode)
    } else if pack.show {
        let stem = file_name.rfind('.').map_or(file_name, |i| &file_name[..i]);
        match ep_parts(stem) {
            (s, e, said) if e > 0 => (if said || s > 0 { s } else { pack.season }, e),
            _ => return Ok(None),
        }
    } else {
        let name = first_name(&[&named.title, file_name]);
        let film = new(TitleKind::Movie, &name, first_year(&[named.year]));
        return find_or_add(c, film).map(Some);
    };
    let from_pack = if pack.show {
        (pack.title.as_str(), pack.year)
    } else {
        ("", 0)
    };
    let name = first_name(&[from_pack.0, &named.title]);
    if name.is_empty() {
        return Ok(None);
    }
    let year = first_year(&[from_pack.1, named.year]);
    let show = find_or_add(c, new(TitleKind::Show, &name, year))?;
    let season = ensure_season(c, &show, season)?;
    let title = format!("Episode {episode}");
    ensure_episode(c, &season, episode, &title).map(Some)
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
            crate::unix_now(),
        ],
    )?;
    Ok(())
}
