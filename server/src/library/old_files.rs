//! What older servers kept in files beside the database: progress (`watch.json`, and
//! `watch-<id>.json` for a profile of its own), TMDB's answers (`tmdb/*.json`), and what was
//! read out of and heard in the videos (`mediainfo.json`, `markers.json`).
//!
//! Read at each start and never written, so nothing in them is lost and nothing newer is
//! undone.

use super::local::{Details, Heard};
use super::media_info::{tidy, AR_VERSION, MI_LEGACY, MI_VERSION};
use super::store::{get_file, need_edition};
use super::tmdb::{keep_details_in, keep_match_in};
use super::{Library, Result, Span, TitleKind};
use crate::disk::read_map;
use crate::library::folder::Video;
use crate::library::markers;
use rusqlite::{params, OptionalExtension};
use shared::json::{self, Value};
use std::collections::HashMap;
use std::path::Path;

/// What was found out about a file of this size and time.
struct Dated<T> {
    size: i64,
    mtime: i64,
    found: T,
}

/// What older servers found out about the videos, by path.
#[derive(Default)]
pub struct OldFiles {
    details: HashMap<String, Dated<Details>>,
    heard: HashMap<String, Dated<Heard>>,
}

impl OldFiles {
    pub fn read(state: &Path) -> OldFiles {
        // The newer of the two places a server kept them in.
        let kept = |name: &str| {
            let newer = state.join("v2").join(name);
            read_map(&if newer.exists() {
                newer
            } else {
                state.join(name)
            })
            .into_iter()
        };
        let details = kept("mediainfo.json").filter_map(|(path, e)| Some((path, details(&e)?)));
        let heard = kept("markers.json").filter_map(|(path, e)| Some((path, heard(&e)?)));
        OldFiles {
            details: details.collect(),
            heard: heard.collect(),
        }
    }

    pub(super) fn details(&self, v: &Video) -> Option<Details> {
        still(&self.details, v).cloned()
    }

    pub(super) fn heard(&self, v: &Video) -> Option<&Heard> {
        still(&self.heard, v)
    }
}

/// What was found out, if the file hasn't changed since.
fn still<'a, T>(all: &'a HashMap<String, Dated<T>>, v: &Video) -> Option<&'a T> {
    let known = all.get(v.file.to_str()?)?;
    (known.size == v.size && known.mtime == v.added).then_some(&known.found)
}

fn dated<T>(e: &Value, found: T) -> Dated<T> {
    Dated {
        size: e.n("size") as i64,
        mtime: e.n("mtime") as i64,
        found,
    }
}

fn details(e: &Value) -> Option<Dated<Details>> {
    let version = e.n("v") as i64;
    let info = e.get("info").filter(|i| matches!(i, Value::Obj(_)))?;
    if version != MI_VERSION && version != MI_LEGACY {
        return None;
    }
    let shape_version = e.n("arv") as i64;
    let mut info = tidy(info);
    if shape_version != AR_VERSION {
        info.remove("ar");
    }
    let found = Details {
        info,
        version,
        shape_version,
    };
    Some(dated(e, found))
}

fn heard(e: &Value) -> Option<Dated<Heard>> {
    let span = |key: &str| -> Option<Span> {
        let (start, end) = match e.get(key)?.arr() {
            [start, end, ..] => (start.num()?, end.num()?),
            _ => return None,
        };
        (end > start && start >= 0.0).then_some((start, end))
    };
    let found = Heard {
        peers: e.n("peers") as usize,
        intro: span("intro"),
        credits: span("credits"),
    };
    (e.n("v") as i64 == markers::VERSION).then(|| dated(e, found))
}

impl Library {
    /// Brings in the titles folders were matched to, and TMDB's details, where the library has
    /// none.
    pub fn bring_in_old_tmdb(&self, state: &Path) -> Result<()> {
        let read = |name: &str| read_map(&state.join("tmdb").join(name));
        let mut c = self.lock();
        let tx = c.transaction()?;
        for (folder, m) in read("matches.json") {
            let by_hand = m.get("pinned").and_then(Value::bool) == Some(true);
            if super::tmdb::match_in(&tx, &folder)?.is_none() {
                keep_match_in(&tx, &folder, m.n("id") as i64, by_hand, m.n("at"))?;
            }
        }
        let files = [
            ("movies.json", TitleKind::Movie),
            ("shows.json", TitleKind::Show),
            ("seasons.json", TitleKind::Season),
        ];
        for (file, kind) in files {
            for (key, details) in read(file) {
                let news = super::tmdb::details_in(&tx, kind, &key)?.is_none();
                if news && matches!(details, Value::Obj(_)) {
                    keep_details_in(&tx, kind, &key, &details)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Brings a profile's old file in, where the library knows nothing newer about a film.
    /// Films it doesn't have are passed over. Returns how many places it wrote.
    pub fn bring_in_old_progress(&self, profile_id: &str, file: &Path) -> Result<usize> {
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let Ok(Value::Obj(films)) = json::parse(&text) else {
            let damaged = format!("{} is damaged", file.display());
            return Err(std::io::Error::other(damaged).into());
        };
        let mut c = self.lock();
        let tx = c.transaction()?;
        let mut written = 0;
        for (app_id, old) in &films {
            if !matches!(old, Value::Obj(_)) {
                continue;
            }
            let file_id: Option<String> = tx
                .query_row(
                    "SELECT file_id FROM v1_aliases WHERE v1_id = ?1 AND file_id IS NOT NULL",
                    [app_id],
                    |r| r.get(0),
                )
                .optional()?;
            let film = file_id.map(|id| get_file(&tx, &id)).transpose()?.flatten();
            // A file that replaced another isn't the one the old progress was made on.
            let Some(film) = film.filter(|f| !f.identity_key.starts_with("local-revision:")) else {
                continue;
            };
            let at = old.n("at");
            if let Some(Value::Obj(sessions)) = old.get("sequences") {
                for (session, seq) in sessions.iter().take(2) {
                    let Some(seq) = seq.num() else { continue };
                    tx.execute(
                        "INSERT INTO watch_sequences (profile_id, edition_id, session_id,
                             last_seq, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT (profile_id, edition_id, session_id) DO UPDATE SET
                             last_seq = MAX(last_seq, excluded.last_seq)",
                        params![profile_id, film.edition_id, session, seq as i64, at],
                    )?;
                }
            }
            // Watched with a position was a rewatch left part-way: it's part-way.
            let pos = (old.n("pos") as i64).max(0);
            let watched = pos == 0 && old.get("watched").and_then(Value::bool) == Some(true);
            written += tx.execute(
                "INSERT INTO watch_state (profile_id, edition_id, title_id, pos_ms, dur_ms,
                     watched, plays, last_file_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (profile_id, edition_id) DO UPDATE SET
                     pos_ms = excluded.pos_ms, dur_ms = excluded.dur_ms,
                     watched = excluded.watched, plays = MAX(plays, excluded.plays),
                     last_file_id = excluded.last_file_id, updated_at = excluded.updated_at
                 WHERE updated_at < excluded.updated_at",
                params![
                    profile_id,
                    film.edition_id,
                    need_edition(&tx, &film.edition_id)?.title_id,
                    pos,
                    (old.n("dur") as i64).max(0),
                    watched,
                    (old.n("plays") as i64).max(0),
                    film.id,
                    at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(written)
    }
}
