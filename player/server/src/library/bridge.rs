//! What the server around the library needs of it beyond the model: v1 watch progress read
//! and imported by v1 id, which titles live only in the cloud, the files still waiting for a
//! scrub strip, and the TorBox file behind a stream.

use super::model::{StorageKind, Title, TitleKind};
use super::store::{
    best_storage, editions_of, files_of, get_file, locations_of, need_title, titles_of_kind,
};
use super::watch::title_summary;
use super::{Library, Result};
use crate::json::JsonExt;
use crate::json::Value;
use crate::watch::WState;
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;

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

/// A cloud-only file whose opening or saved resume window should be warmed while idle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudWarmJob {
    pub file_id: String,
    pub torbox: (u64, u64),
    /// Saved resume position in milliseconds (0 = warm the opening).
    pub resume_ms: i64,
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

    /// Resolve the one playing file without materializing every viewer's history.
    pub(crate) fn latest_watch(&self, id: &str) -> Result<Option<WState>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT w.pos_ms,w.dur_ms,w.watched,w.plays,w.updated_at
             FROM v1_aliases a JOIN files f ON f.id=a.file_id
             JOIN watch_state w ON w.edition_id=f.edition_id
             WHERE a.v1_id=?1 ORDER BY w.updated_at DESC LIMIT 1",
                [id],
                |r| {
                    Ok(WState {
                        pos: r.get(0)?,
                        dur: r.get(1)?,
                        watched: r.get(2)?,
                        plays: r.get(3)?,
                        at: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Brings a profile's v1 progress (`watch.json`) in. Each v1 id lands on its file's
    /// edition when the library has no state there yet or an older one, so running it again
    /// (every start) changes nothing and never undoes newer v2 progress. Returns how many
    /// states were written. Ids the library doesn't know are skipped.
    pub fn import_v1_watch(&self, profile_id: &str, watch: &crate::watch::Watch) -> Result<usize> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let mut n = 0;
        for (v1_id, s) in watch.entries() {
            let target = tx
                .prepare_cached(
                    "SELECT f.id,f.edition_id,e.title_id
                   FROM v1_aliases a JOIN files f ON f.id=a.file_id
                   JOIN editions e ON e.id=f.edition_id
                  WHERE a.v1_id=?1 AND f.identity_key NOT GLOB 'local-revision:*'",
                )?
                .query_row([v1_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .optional()?;
            let Some((file_id, edition_id, title_id)) = target else {
                continue;
            };
            for (session, seq) in watch.sequences(v1_id) {
                tx.execute("INSERT INTO watch_sequences(profile_id,edition_id,session_id,last_seq,updated_at)
                    VALUES(?1,?2,?3,?4,?5) ON CONFLICT(profile_id,edition_id,session_id)
                    DO UPDATE SET last_seq=MAX(last_seq,excluded.last_seq)", params![profile_id,edition_id,session,seq,s.at])?;
            }
            // Never finished and part-way at once (`watch.json` repairs this on load too).
            let watched = s.watched && s.pos <= 0;
            n += tx.execute(
                "INSERT INTO watch_state (profile_id, edition_id, title_id, pos_ms, dur_ms,
                     watched, plays, last_file_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (profile_id, edition_id) DO UPDATE SET
                     pos_ms = excluded.pos_ms, dur_ms = excluded.dur_ms,
                     watched = excluded.watched, plays = MAX(plays, excluded.plays),
                     last_file_id = excluded.last_file_id, updated_at = excluded.updated_at
                 WHERE watch_state.updated_at < excluded.updated_at",
                params![
                    profile_id,
                    edition_id,
                    title_id,
                    if watched { 0 } else { s.pos.max(0) },
                    s.dur.max(0),
                    watched,
                    s.plays.max(0),
                    file_id,
                    s.at,
                ],
            )?;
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

    /// Up to `limit` cloud-only files to warm on disk while idle: in-progress items first
    /// (most recently watched, with their resume position), then recently added unwatched
    /// items (opening window). Files with a local permanent copy or already marked watched
    /// without active progress are excluded.
    pub fn cloud_warm_targets(&self, limit: usize) -> Result<Vec<CloudWarmJob>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT f.id, l.torbox_torrent_id, l.torbox_file_id,
                    COALESCE((
                        SELECT w.pos_ms FROM watch_state w
                         WHERE w.edition_id = f.edition_id
                           AND w.watched = 0 AND w.pos_ms > 0
                           AND (w.last_file_id IS NULL OR w.last_file_id = f.id)
                         ORDER BY w.updated_at DESC LIMIT 1
                    ), 0) AS resume_ms,
                    COALESCE((
                        SELECT MAX(w.updated_at) FROM watch_state w
                         WHERE w.edition_id = f.edition_id
                           AND w.watched = 0 AND w.pos_ms > 0
                           AND (w.last_file_id IS NULL OR w.last_file_id = f.id)
                    ), 0.0) AS resume_at
               FROM files f
               JOIN storage_locations l ON l.file_id = f.id
                 AND l.kind = 'torbox_remote' AND l.available = 1
                 AND l.torbox_torrent_id IS NOT NULL AND l.torbox_file_id IS NOT NULL
              WHERE NOT EXISTS (
                    SELECT 1 FROM storage_locations lp
                     WHERE lp.file_id = f.id AND lp.kind = 'local_permanent' AND lp.available = 1
                )
                AND (
                    EXISTS (
                        SELECT 1 FROM watch_state w
                         WHERE w.edition_id = f.edition_id AND w.watched = 0 AND w.pos_ms > 0
                           AND (w.last_file_id IS NULL OR w.last_file_id = f.id)
                    )
                    OR NOT EXISTS (
                        SELECT 1 FROM watch_state w
                         WHERE w.edition_id = f.edition_id AND w.watched = 1
                    )
                )
              GROUP BY f.id
              ORDER BY (resume_ms > 0) DESC, resume_at DESC, f.added_at DESC
              LIMIT ?1",
        )?;
        let rows = st.query_map([limit as i64], |r| {
            Ok(CloudWarmJob {
                file_id: r.get(0)?,
                torbox: (r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64),
                resume_ms: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
                let mut v = crate::jobj! {
                    "id" => t.id.as_str(),
                    "kind" => t.kind.as_str(),
                    "title" => t.title.as_str(),
                };
                if t.year != 0 {
                    v.push("year", t.year);
                }
                v.push_some("tmdb_id", t.tmdb_id);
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
                        Value::Array(v1.iter().map(|s| Value::from(s.as_str())).collect()),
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
                let mut storage = crate::jobj! { "files" => files, "bytes" => bytes };
                let mut by_kind: Vec<(&str, usize)> = kinds.into_iter().collect();
                by_kind.sort();
                for (k, n) in by_kind {
                    storage.push(k, n);
                }
                v.push("storage", storage);
                v.push_some("quality", quality.to_json());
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
        let ar = i.get("ar").and_then(Value::as_f64).filter(|a| *a > 0.5);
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
        let mut o = crate::jobj! { "res" => res.as_str() };
        o.push_nonempty("hdr", hdr);
        o.push_nonempty("audio", audio);
        o.push_some("ar", *ar);
        if self.mixed {
            o.push("mixed", true);
        }
        Some(o)
    }
}
