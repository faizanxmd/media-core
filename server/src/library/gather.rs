//! Filling the library from its sources: the library folder (`folder::Folder`) and the TorBox
//! account (`Torrent`).
//!
//! Both may run as often as they like. A file is found again by its local path and revision, or
//! by `torbox:<infohash>:<file id>:<size>`, so a re-added torrent with a new TorBox id lands on
//! the very same file, edition and watch history. A new file always starts a new edition:
//! files are never folded into an edition on a guess. What a source no longer has is marked
//! unavailable, never deleted, so watch history and the other sources' locations stay.

use super::local::{details_of, heard_in, retime, save_details, save_heard, Details};
use super::media_info::{read_details, AR_VERSION, MI_LEGACY};
use super::model::{MediaFile, StorageKind, Title, TitleKind};
use super::old_files::OldFiles;
use super::store::{
    children_of, edition_label, ensure_episode, ensure_season, file_at_local_rel, file_by_identity,
    find_title, get_file, get_title, insert_edition, insert_file, insert_title, need_edition,
    need_title, set_alias, update_file_facts, update_title_text, upsert_location, FileFacts,
    LocationUpsert, NewTitle, Timeline,
};
use super::tmdb::{details_in, match_in, of_a_show, tmeta};
use super::{Library, Result};
use crate::library::folder::{title_folder, Folder, Season, Show, Sub, Video};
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
    /// has there. New videos are read, except those an older server already did (`old`).
    pub fn sync_folder(&self, folder: &Folder, old: &OldFiles) -> Result<SyncReport> {
        // Files are looked into before the database is locked.
        let videos = folder.videos();
        let mut news: HashMap<&str, News> = videos.map(|v| (v.rel.as_str(), news(v))).collect();
        for v in self.unread(folder, &news)? {
            let read = old.details(v).or_else(|| read_details(&v.file, v.size));
            if let Some(news) = news.get_mut(v.rel.as_str()) {
                news.details = read;
            }
        }
        self.gather(StorageKind::LocalPermanent, |g| {
            for film in &folder.films {
                let meta = film_meta(g.c, title_folder(&film.rel))?;
                let title = &film.title;
                g.local_video(film, None, title, meta, &news[film.rel.as_str()])?;
            }
            for show in &folder.shows {
                g.local_show(show, &news, old)?;
            }
            Ok(())
        })
    }

    /// The videos nothing on this disk has read yet, or only a version too old to show.
    fn unread<'a>(&self, folder: &'a Folder, news: &HashMap<&str, News>) -> Result<Vec<&'a Video>> {
        let c = self.lock();
        let mut unread = Vec::new();
        for v in folder.videos() {
            let revision = news[v.rel.as_str()].revision.as_deref();
            let known = known_local_file(&c, v, revision)?.file;
            let read = known.map(|f| details_of(&c, &f.id)).transpose()?.flatten();
            if read.is_none_or(|d| d.version < MI_LEGACY) {
                unread.push(v);
            }
        }
        Ok(unread)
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
            describe_episodes(g.c)
        })
    }

    /// Gives seasons and episodes what TMDB has told about them since.
    pub(crate) fn describe_episodes(&self) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        describe_episodes(&tx)?;
        Ok(tx.commit()?)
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
                   AND titles.id IN (t.id, t.parent_id, t.show_id))",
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
    fn local_show(
        &mut self,
        show: &Show,
        news: &HashMap<&str, News>,
        old: &OldFiles,
    ) -> Result<()> {
        let c = self.c;
        let tmdb = match_in(c, &show.folder)?.filter(|&id| id > 0);
        let season_meta = |n: i32| match tmdb {
            Some(id) => details_in(c, TitleKind::Season, &format!("{id}/{n}")),
            None => Ok(None),
        };
        let meta = tmdb.map(|id| details_in(c, TitleKind::Show, &id.to_string()));
        let mut meta = meta.transpose()?.flatten().map(|m| tmeta(&m));
        // TMDB's show poster is the newest season's: with one season here, show its own.
        if let (Some(m), [only]) = (meta.as_mut(), &show.seasons[..]) {
            let season = season_meta(only.number)?;
            if let Some(season) = season.filter(|s| !s.s("poster").is_empty()) {
                m.set("poster", season.s("poster"));
            }
        }
        let title = match aliased_title(c, &show.id)? {
            Some(t) => t,
            None => {
                let videos = show.seasons.iter().flat_map(|s| &s.episodes);
                let added = videos.map(|e| e.added).max().unwrap_or(0);
                let (name, year) = (&show.title, show.year);
                find_or_add(c, new_title(TitleKind::Show, name, year, added, &meta))?
            }
        };
        self.describe(&title, &show.title, show.year, meta.as_ref())?;
        self.name(&show.id, &title, None, Some(&show.folder))?;
        for season in &show.seasons {
            let meta = season_meta(season.number)?;
            let title = self.local_season(&title, &show.folder, season, meta.as_ref())?;
            for ep in &season.episodes {
                let meta = episode_meta(meta.as_ref(), ep.episode);
                let named = meta.as_ref().map_or("", |m| m.s("title")).to_string();
                let named = if named.is_empty() { &ep.title } else { &named };
                let file =
                    self.local_video(ep, Some(&title), named, meta, &news[ep.rel.as_str()])?;
                if let (None, Some(heard)) = (heard_in(c, &file)?, old.heard(ep)) {
                    save_heard(c, &file, heard)?;
                    retime(c, &file, TitleKind::Episode)?;
                }
            }
        }
        Ok(())
    }

    fn local_season(
        &self,
        show: &Title,
        folder: &str,
        season: &Season,
        meta: Option<&Value>,
    ) -> Result<Title> {
        let title = match aliased_title(self.c, &season.id)? {
            Some(t) if t.kind == TitleKind::Season => t,
            _ => ensure_season(self.c, show, season.number)?,
        };
        if let Some(meta) = meta.map(tmeta) {
            let (id, name) = (&title.id, &title.title);
            update_title_text(self.c, id, name, title.year, None, Some(&meta))?;
        }
        // What its id is the `path_id` of.
        let rel = format!("{folder}#s{}", season.number);
        self.name(&season.id, &title, None, Some(&rel))?;
        Ok(title)
    }

    /// A film, or an episode of `season`. Returns its file's id.
    fn local_video(
        &mut self,
        v: &Video,
        season: Option<&Title>,
        name: &str,
        meta: Option<Value>,
        news: &News,
    ) -> Result<String> {
        let c = self.c;
        self.report.files_seen += 1;
        let revision = news.revision.as_deref();
        let Known {
            file: known,
            identity,
            replaces,
        } = known_local_file(c, v, revision)?;
        if let Some(old) = replaces {
            c.execute(
                "DELETE FROM storage_locations WHERE kind = 'local_permanent' AND file_id = ?1",
                [&old],
            )?;
        }
        let title = match (&known, season) {
            (Some(f), _) => title_of_file(c, f)?,
            (None, Some(season)) => ensure_episode(c, season, v.episode, name)?,
            (None, None) => {
                find_or_add(c, new_title(TitleKind::Movie, name, v.year, v.added, &meta))?
            }
        };
        self.describe(&title, name, v.year, meta.as_ref())?;
        let facts = FileFacts {
            filename: v.rel.rsplit('/').next().unwrap_or(&v.rel).to_string(),
            size_bytes: v.size,
            manifest: local_manifest(v, revision),
            added_at: v.added,
            ..FileFacts::default()
        };
        let file = match known {
            Some(f) => {
                update_file_facts(c, &f.id, &facts)?;
                f
            }
            None => {
                let label = edition_label(&facts.filename);
                let none = Timeline::default();
                let e = insert_edition(c, &title.id, &label, &identity, &none)?;
                insert_file(c, &e.id, &identity, &facts)?
            }
        };
        if let Some(details) = &news.details {
            save_details(c, &file.id, details)?;
        } else if let Some(mut old) = details_of(c, &file.id)? {
            // A shape measured in an older way isn't shown.
            if old.shape_version != AR_VERSION && old.info.get("ar").is_some() {
                old.info.remove("ar");
                save_details(c, &file.id, &old)?;
            }
        }
        retime(c, &file.id, title.kind)?;
        let place = LocationUpsert {
            local_path: Some(v.file.to_str().unwrap_or_default().to_string()),
            rel_path: Some(v.rel.clone()),
            available: true,
            ..LocationUpsert::default()
        };
        upsert_location(c, &file.id, StorageKind::LocalPermanent, &place)?;
        self.name(&v.id, &title, Some(&file), Some(&v.rel))?;
        self.seen.insert(file.id.clone());
        Ok(file.id)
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
            duration_ms: Timeline::of(info).duration_ms,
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
                let edition = edition_for(c, &title, name, &identity, &Timeline::of(info))?;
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
    fn describe(&self, title: &Title, name: &str, year: i32, meta: Option<&Value>) -> Result<()> {
        update_title_text(self.c, &title.id, name, year, tmdb_id(meta), meta)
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

/// What the disk says of a video beyond its name.
struct News {
    revision: Option<String>,
    /// What was read out of it, when that was needed.
    details: Option<Details>,
}

fn news(v: &Video) -> News {
    News {
        revision: revision(v),
        details: None,
    }
}

fn film_meta(c: &Connection, folder: &str) -> Result<Option<Value>> {
    let Some(id) = match_in(c, folder)?.filter(|&id| id > 0) else {
        return Ok(None);
    };
    let details = details_in(c, TitleKind::Movie, &id.to_string())?;
    Ok(details.map(|m| tmeta(&m)))
}

fn episode_meta(season: Option<&Value>, episode: i32) -> Option<Value> {
    let found = season?.get("episodes")?.get(&episode.to_string())?;
    matches!(found, Value::Obj(_)).then(|| tmeta(found))
}

fn tmdb_id(meta: Option<&Value>) -> Option<i64> {
    meta.map(|m| m.n("tmdb") as i64).filter(|&id| id > 0)
}

fn new_title(kind: TitleKind, name: &str, year: i32, added: i64, meta: &Option<Value>) -> NewTitle {
    NewTitle {
        tmdb_id: tmdb_id(meta.as_ref()),
        metadata: meta.clone(),
        added_at: added,
        ..NewTitle::new(kind, name, year)
    }
}

/// Tells a video from another that took its place: that one may have the same size and time.
fn revision(v: &Video) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = v.file.metadata().ok()?;
        let (dev, ino) = (m.dev(), m.ino());
        Some(format!("{dev}:{ino}:{}:{}", m.mtime(), m.mtime_nsec()))
    }
    #[cfg(not(unix))]
    None
}

/// The revision, and the subtitles beside the video: `{lang, label, mime, forced, file}`.
fn local_manifest(v: &Video, revision: Option<&str>) -> Option<Value> {
    if revision.is_none() && v.subs.is_empty() {
        return None;
    }
    let mut m = Value::obj();
    if let Some(revision) = revision {
        m.push("revision", revision);
    }
    let sub = |s: &Sub| {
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
    m.push("subs", v.subs.iter().map(sub).collect::<Vec<_>>());
    Some(m)
}

/// What the library has for a video in the folder.
struct Known {
    file: Option<MediaFile>,
    /// The identity a new one gets.
    identity: String,
    /// The file that was at its path before.
    replaces: Option<String>,
}

/// The file the library has for this video, if any. Another video at the same path is a new
/// file: it mustn't get the old one's timeline, scrub pictures or TorBox copy.
fn known_local_file(c: &Connection, v: &Video, revision: Option<&str>) -> Result<Known> {
    let identity = format!("local:{}", v.rel);
    let known = match file_at_local_rel(c, &v.rel)? {
        Some(id) => get_file(c, &id)?,
        None => file_by_identity(c, &identity)?,
    };
    let as_known = |file, identity, replaces| Known {
        file,
        identity,
        replaces,
    };
    let Some(old) = known else {
        return Ok(as_known(None, identity, None));
    };
    let before = old.manifest.as_ref().map_or("", |m| m.s("revision"));
    let replaced = old.size_bytes != v.size
        || match revision {
            Some(now) if !before.is_empty() => now != before,
            _ => old.identity_key.starts_with("local") && v.added > 0 && v.added != old.added_at,
        };
    if !replaced {
        return Ok(as_known(Some(old), identity, None));
    }
    let revision = revision.unwrap_or("");
    let identity = format!("local-revision:{}:{}:{revision}:{}", v.size, v.added, v.rel);
    let file = file_by_identity(c, &identity)?;
    Ok(as_known(file, identity, Some(old.id)))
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

/// TMDB's names, texts and pictures for the seasons it has told about, and their episodes. A
/// file at TorBox says only which episode it is.
fn describe_episodes(c: &Connection) -> Result<()> {
    let seasons: Vec<(String, String)> = {
        let mut st = c.prepare_cached(
            "SELECT t.id, s.tmdb_id || '/' || t.season_num
             FROM titles t JOIN titles s ON s.id = t.show_id
             WHERE t.kind = 'season' AND s.tmdb_id > 0",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, key) in seasons {
        let Some(told) = details_in(c, TitleKind::Season, &key)? else {
            continue;
        };
        let season = need_title(c, &id)?;
        let meta = tmeta(&told);
        update_title_text(c, &id, &season.title, season.year, None, Some(&meta))?;
        for episode in children_of(c, &id)? {
            let Some(meta) = episode_meta(Some(&told), episode.episode_num.unwrap_or(0)) else {
                continue;
            };
            let name = match meta.s("title") {
                "" => &episode.title,
                name => name,
            };
            update_title_text(c, &episode.id, name, episode.year, None, Some(&meta))?;
        }
    }
    Ok(())
}

/// TMDB's id and text for a title (a film, or an episode's show) that doesn't have them yet.
fn fill_title_meta(c: &Connection, title: &Title, h: &TitleHint) -> Result<()> {
    let target = match (title.kind, &title.show_id) {
        (TitleKind::Episode, Some(show)) => show.clone(),
        _ => title.id.clone(),
    };
    if let (Some(told), Some(name)) = (&h.metadata, &h.title) {
        // Episodes were once looked up as films: the film's name and text go.
        let has = need_title(c, &target)?;
        let film = has.metadata.as_ref().is_some_and(|m| !of_a_show(m));
        if has.kind == TitleKind::Show && film && of_a_show(told) {
            return update_title_text(c, &target, name, h.year, h.tmdb_id, Some(told));
        }
    }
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
