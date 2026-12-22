//! Progress from before the database: `watch.json`, and `watch-<id>.json` for a profile of
//! its own. Read at each start and never written, so nothing in them is lost and nothing
//! newer is undone.

use super::store::{get_file, need_edition};
use super::{Library, Result};
use rusqlite::{params, OptionalExtension};
use shared::json::{self, Value};
use std::path::Path;

impl Library {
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
