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
use crate::watch::WState;
use rusqlite::{params, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// A file waiting for its scrub strip, and where its bytes can be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbJob {
    pub file_id: String,
    /// The v1 ids the file is shown under (a library file's `path_id`, a cloud id).
    pub v1_ids: Vec<String>,
    /// The library copy's absolute path, when there is one.
    pub local_path: Option<String>,
    /// TorBox's `(torrent id, file id)`, when the file is in the account.
    pub torbox: Option<(u64, u64)>,
}

/// A TorBox file the library knows: its v2 id, identity and a name for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudFile {
    pub file_id: String,
    pub identity_key: String,
    pub label: String,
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
    pub fn import_v1_watch(&self, profile_id: &str, entries: &[(String, WState)]) -> Result<usize> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let mut n = 0;
        for (v1_id, s) in entries {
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

    /// Films and shows (the top-level titles) with a copy in the library folder.
    pub fn local_title_ids(&self) -> Result<HashSet<String>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT DISTINCT COALESCE(t.show_id, t.id) FROM storage_locations l
               JOIN files f ON f.id = l.file_id
               JOIN editions e ON e.id = f.edition_id
               JOIN titles t ON t.id = e.title_id
             WHERE l.available = 1 AND l.kind = 'local_permanent'",
        )?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Films (or shows) the server can play only from the cloud, as v1 grid items: what the
    /// library folder's catalog doesn't already list.
    pub fn v1_cloud_items(&self, profile_id: Option<&str>, kind: TitleKind) -> Result<Vec<Value>> {
        let local = self.local_title_ids()?;
        let all = match kind {
            TitleKind::Show => self.v1_shows(profile_id)?,
            _ => self.v1_movies(profile_id)?,
        };
        Ok(all
            .into_iter()
            .filter(|v| !local.contains(v.s("title_id")))
            .collect())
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
            let mut job = ThumbJob {
                file_id: id.clone(),
                v1_ids: Vec::new(),
                local_path: None,
                torbox: None,
            };
            for l in locations_of(&c, &id)?.into_iter().filter(|l| l.available) {
                match l.kind {
                    StorageKind::LocalPermanent => job.local_path = l.local_path,
                    StorageKind::TorBoxRemote => {
                        if let (Some(t), Some(f)) = (l.torbox_torrent_id, l.torbox_file_id) {
                            job.torbox = Some((t as u64, f as u64));
                        }
                    }
                    _ => {}
                }
            }
            let mut st =
                c.prepare_cached("SELECT v1_id FROM v1_aliases WHERE file_id = ?1 ORDER BY rowid")?;
            let rows = st.query_map([&id], |r| r.get(0))?;
            job.v1_ids = rows.collect::<rusqlite::Result<_>>()?;
            out.push(job);
        }
        Ok(out)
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
                for p in &playable {
                    for e in editions_of(&c, &p.id)? {
                        editions += 1;
                        for f in files_of(&c, &e.id)? {
                            files += 1;
                            bytes += f.size_bytes;
                            if let Some(b) = best_storage(&c, &f.id)? {
                                *kinds.entry(b.primary.kind.as_str()).or_default() += 1;
                            }
                        }
                    }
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
