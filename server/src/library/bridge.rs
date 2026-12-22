//! What the server around the library needs of it beyond the model: v1 watch progress read
//! and imported by v1 id, which titles live only in the cloud, the files still waiting for a
//! scrub strip, and the TorBox file behind a stream.

use super::model::{StorageKind, Title, TitleKind};
use super::store::{
    best_storage, editions_of, files_of, get_file, locations_of, need_title, titles_of_kind,
};
use super::watch::title_summary;
use super::{Library, Result};
use crate::json::Value;
use crate::library::old_watch::WState;
use crate::playing::films::Place;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;

/// A file waiting for its scrub strip, and where its bytes can be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbJob {
    pub file_id: String,
    /// The v1 ids the file is shown under (a library file's `path_id`, a cloud id).
    pub v1_ids: Vec<String>,
    /// The library copy when there is one, else the file at TorBox.
    pub place: Place,
}

/// A TorBox file the library knows: its v2 id, identity and a name for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudFile {
    pub file_id: String,
    pub identity_key: String,
    pub label: String,
    pub filename: String,
}

impl Library {
    /// A profile's progress keyed by every v1 id shown for it: each file's ids get its
    /// edition's state, so `/api/v1` code written for `watch.json` reads the library as is.
    pub fn v1_watch_states(&self, profile_id: &str) -> Result<Vec<(String, WState)>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT a.v1_id, w.pos_ms, w.dur_ms, w.watched, w.plays, w.updated_at
               FROM watch_state w
               JOIN files f ON f.edition_id = w.edition_id
               JOIN v1_aliases a ON a.file_id = f.id
             WHERE w.profile_id = ?1",
        )?;
        let rows = st.query_map([profile_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                WState {
                    pos: r.get(1)?,
                    dur: r.get(2)?,
                    watched: r.get(3)?,
                    plays: r.get(4)?,
                    at: r.get(5)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Brings a profile's v1 progress (`watch.json`) in. Each v1 id lands on its file's
    /// edition when the library has no state there yet or an older one, so running it again
    /// (every start) changes nothing and never undoes newer v2 progress. Returns how many
    /// states were written. Ids the library doesn't know are skipped.
    pub fn import_v1_watch(
        &self,
        profile_id: &str,
        watch: &crate::library::old_watch::Watch,
    ) -> Result<usize> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let mut n = 0;
        for (v1_id, s) in &watch.entries() {
            let file_id: Option<String> = tx
                .query_row(
                    "SELECT file_id FROM v1_aliases WHERE v1_id = ?1 AND file_id IS NOT NULL",
                    [v1_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(id) = file_id else { continue };
            let Some(file) = get_file(&tx, &id)? else {
                continue;
            };
            if file.identity_key.starts_with("local-revision:") {
                continue;
            }
            let title_id: String = tx.query_row(
                "SELECT title_id FROM editions WHERE id = ?1",
                [&file.edition_id],
                |r| r.get(0),
            )?;
            let existing: Option<f64> = tx
                .query_row(
                    "SELECT updated_at FROM watch_state WHERE profile_id = ?1 AND edition_id = ?2",
                    params![profile_id, file.edition_id],
                    |r| r.get(0),
                )
                .optional()?;
            for (session, seq) in watch.sequences(v1_id) {
                tx.execute("INSERT INTO watch_sequences(profile_id,edition_id,session_id,last_seq,updated_at)
                    VALUES(?1,?2,?3,?4,?5) ON CONFLICT(profile_id,edition_id,session_id)
                    DO UPDATE SET last_seq=MAX(last_seq,excluded.last_seq)", params![profile_id,file.edition_id,session,seq,s.at])?;
            }
            if existing.is_some_and(|at| at >= s.at) {
                continue;
            }
            // Never finished and part-way at once (`watch.json` repairs this on load too).
            let watched = s.watched && s.pos <= 0;
            tx.execute(
                "INSERT INTO watch_state (profile_id, edition_id, title_id, pos_ms, dur_ms,
                     watched, plays, last_file_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (profile_id, edition_id) DO UPDATE SET
                     pos_ms = excluded.pos_ms, dur_ms = excluded.dur_ms,
                     watched = excluded.watched, plays = MAX(plays, excluded.plays),
                     last_file_id = excluded.last_file_id, updated_at = excluded.updated_at",
                params![
                    profile_id,
                    file.edition_id,
                    title_id,
                    if watched { 0 } else { s.pos.max(0) },
                    s.dur.max(0),
                    watched,
                    s.plays.max(0),
                    file.id,
                    s.at,
                ],
            )?;
            n += 1;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Roll back both deletes if the profile list cannot be saved.
    pub(crate) fn delete_profile_history(
        &self,
        id: &str,
        save: impl FnOnce() -> std::result::Result<(), (u16, String)>,
    ) -> std::result::Result<(), (u16, String)> {
        let failed = |e: rusqlite::Error| (503, e.to_string());
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(failed)?;
        tx.execute("DELETE FROM watch_sequences WHERE profile_id=?1", [id])
            .map_err(failed)?;
        tx.execute("DELETE FROM watch_state WHERE profile_id=?1", [id])
            .map_err(failed)?;
        save()?;
        tx.commit().map_err(failed)
    }

    /// Scrub strip sizes by v1 id, for files that have a v2 strip.
    pub fn v1_thumb_counts(&self) -> Result<HashMap<String, usize>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT a.v1_id, f.thumb_count FROM files f
               JOIN v1_aliases a ON a.file_id = f.id
             WHERE f.thumb_count > 0",
        )?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Files without a scrub strip that the server can read now, local copies first.
    pub fn files_needing_thumbs(&self, limit: usize) -> Result<Vec<ThumbJob>> {
        let c = self.lock();
        let ids: Vec<String> = {
            let mut st = c.prepare_cached(
                "SELECT f.id FROM files f
                 WHERE f.thumb_count = 0 AND EXISTS (
                     SELECT 1 FROM storage_locations l WHERE l.file_id = f.id
                        AND l.available = 1 AND l.kind IN ('local_permanent', 'torbox_remote'))
                 ORDER BY NOT EXISTS (
                     SELECT 1 FROM storage_locations l WHERE l.file_id = f.id
                        AND l.available = 1 AND l.kind = 'local_permanent'), f.added_at DESC
                 LIMIT ?1",
            )?;
            let rows = st.query_map([limit as i64], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.extend(thumb_job(&c, id)?);
        }
        Ok(out)
    }

    /// The same for one file; None when it has its strip, or can't be read now.
    pub fn file_needing_thumbs(&self, id: &str) -> Result<Option<ThumbJob>> {
        let c = self.lock();
        match get_file(&c, id)? {
            Some(f) if f.thumb_count == 0 => thumb_job(&c, f.id),
            _ => Ok(None),
        }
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

    /// Every film and show with its editions, where its files are, and (with a profile)
    /// how far that profile is: `/api/v2/library`.
    pub fn library_v2_json(&self, profile_id: Option<&str>) -> Result<Vec<Value>> {
        let c = self.lock();
        let mut out = Vec::new();
        for kind in [TitleKind::Movie, TitleKind::Show] {
            for t in titles_of_kind(&c, kind)? {
                let mut v = Value::obj();
                v.push("id", t.id.as_str());
                v.push("kind", t.kind.as_str());
                v.push("title", t.title.as_str());
                if t.year != 0 {
                    v.push("year", t.year);
                }
                if let Some(id) = t.tmdb_id {
                    v.push("tmdb_id", id);
                }
                v.push("added_at", t.added_at);
                // The ids the v1 API and the admin library list show this title under.
                let mut st = c.prepare_cached(
                    "SELECT v1_id FROM v1_aliases WHERE title_id = ?1 AND kind <> 'legacy' ORDER BY rowid",
                )?;
                let v1: Vec<String> = st
                    .query_map([&t.id], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                if !v1.is_empty() {
                    v.push(
                        "v1_ids",
                        Value::Arr(v1.iter().map(|s| Value::from(s.as_str())).collect()),
                    );
                }
                if let Some(p) = t.metadata.as_ref().map(|m| m.s("poster")) {
                    if !p.is_empty() {
                        v.push("poster", p);
                    }
                }
                // The playable titles under it: the film itself, or a show's episodes.
                let playable: Vec<Title> = match kind {
                    TitleKind::Show => super::store::episodes_of_show(&c, &t.id)?,
                    _ => vec![t.clone()],
                };
                let mut editions = 0usize;
                let mut files = 0usize;
                let mut bytes = 0i64;
                let mut kinds: HashMap<&'static str, usize> = HashMap::new();
                let mut quality = QualitySummary::default();
                let mut all_editions = 0usize;
                let mut all_files = 0usize;
                let mut all_bytes = 0i64;
                let mut all_quality = QualitySummary::default();
                for p in &playable {
                    for e in editions_of(&c, &p.id)? {
                        all_editions += 1;
                        let mut ed_avail = false;
                        for f in files_of(&c, &e.id)? {
                            all_files += 1;
                            all_bytes += f.size_bytes;
                            all_quality.add(f.mediainfo.as_ref(), e.is_default);
                            if let Some(b) = best_storage(&c, &f.id)? {
                                ed_avail = true;
                                files += 1;
                                bytes += f.size_bytes;
                                quality.add(f.mediainfo.as_ref(), e.is_default);
                                *kinds.entry(b.primary.kind.as_str()).or_default() += 1;
                            }
                        }
                        if ed_avail {
                            editions += 1;
                        }
                    }
                }
                if files == 0 {
                    editions = all_editions;
                    files = all_files;
                    bytes = all_bytes;
                    quality = all_quality;
                }
                if kind == TitleKind::Show {
                    v.push("episodes", playable.len());
                }
                v.push("editions", editions);
                let mut storage = Value::obj();
                storage.push("files", files);
                storage.push("bytes", bytes);
                let mut by_kind: Vec<(&str, usize)> = kinds.into_iter().collect();
                by_kind.sort();
                for (k, n) in by_kind {
                    storage.push(k, n);
                }
                v.push("storage", storage);
                if let Some(q) = quality.to_json() {
                    v.push("quality", q);
                }
                v.push("available", super::store::title_available(&c, &t.id)?);
                if let Some(p) = profile_id {
                    v.push("watch", title_summary(&c, p, &t)?.to_json());
                }
                out.push(v);
            }
        }
        Ok(out)
    }
}

/// A title's picture and sound at a glance, from its files' own details: the preferred
/// copy's where it has them, and whether other files differ (`mixed`).
#[derive(Default)]
struct QualitySummary {
    first: Option<(String, String, String, Option<f64>)>,
    from_default: bool,
    mixed: bool,
}

impl QualitySummary {
    fn add(&mut self, info: Option<&Value>, is_default: bool) {
        let Some(i) = info else { return };
        let res = i.s("res").to_string();
        if res.is_empty() {
            return;
        }
        let ar = i.get("ar").and_then(Value::num).filter(|a| *a > 0.5);
        let this = (res, i.s("hdr").to_string(), i.s("audio").to_string(), ar);
        match &self.first {
            None => {
                self.first = Some(this);
                self.from_default = is_default;
            }
            Some(f) => {
                if f.0 != this.0 || f.1 != this.1 {
                    self.mixed = true;
                }
                if is_default && !self.from_default {
                    self.first = Some(this);
                    self.from_default = true;
                }
            }
        }
    }

    fn to_json(&self) -> Option<Value> {
        let (res, hdr, audio, ar) = self.first.as_ref()?;
        let mut o = Value::obj();
        o.push("res", res.as_str());
        if !hdr.is_empty() {
            o.push("hdr", hdr.as_str());
        }
        if !audio.is_empty() {
            o.push("audio", audio.as_str());
        }
        if let Some(a) = ar {
            o.push("ar", *a);
        }
        if self.mixed {
            o.push("mixed", true);
        }
        Some(o)
    }
}

fn thumb_job(c: &Connection, id: String) -> Result<Option<ThumbJob>> {
    let (mut disk, mut cloud) = (None, None);
    for l in locations_of(c, &id)?.into_iter().filter(|l| l.available) {
        match l.kind {
            StorageKind::LocalPermanent => disk = l.local_path.map(|p| Place::Disk(p.into())),
            StorageKind::TorBoxRemote => {
                if let (Some(t), Some(f)) = (l.torbox_torrent_id, l.torbox_file_id) {
                    cloud = Some(Place::TorBox {
                        torrent: t as u64,
                        file: f as u64,
                    });
                }
            }
            _ => {}
        }
    }
    let Some(place) = disk.or(cloud) else {
        return Ok(None);
    };
    let mut st =
        c.prepare_cached("SELECT v1_id FROM v1_aliases WHERE file_id = ?1 ORDER BY rowid")?;
    let rows = st.query_map([&id], |r| r.get(0))?;
    Ok(Some(ThumbJob {
        v1_ids: rows.collect::<rusqlite::Result<_>>()?,
        file_id: id,
        place,
    }))
}
