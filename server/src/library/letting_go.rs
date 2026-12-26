//! What a title is made of, for deleting it, and taking out of the database what is gone.

use super::store::{get_title, title_available};
use super::{Library, Result};
use rusqlite::{params, Connection, OptionalExtension};

/// One file of a title that is to be deleted, or of another in the same bundle.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub file_id: String,
    /// The film, or the episode with its season and show.
    pub titles: Vec<String>,
    /// What to call it: a film's name, or the show's with the season.
    pub name: String,
    /// It is in the library folder now.
    pub here: bool,
    /// The TorBox torrent it is or was in.
    pub bundle: Option<Bundle>,
}

/// A TorBox torrent. Its files can only be deleted together.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bundle {
    pub hash: String,
    pub torrent: u64,
}

fn held(c: &Connection, only: &str, what: &str) -> Result<Vec<Held>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT f.id, t.id, t.parent_id, t.show_id,
             CASE WHEN s.id IS NULL THEN t.title
                 WHEN t.season_num = 0 THEN s.title || ' specials'
                 ELSE s.title || ' season ' || COALESCE(t.season_num, 1) END,
             EXISTS (SELECT 1 FROM storage_locations WHERE file_id = f.id AND available = 1
                 AND kind = 'local_permanent'),
             b.infohash, b.torbox_torrent_id
         FROM files f JOIN editions e ON e.id = f.edition_id JOIN titles t ON t.id = e.title_id
             LEFT JOIN titles s ON s.id = t.show_id
             LEFT JOIN storage_locations b ON b.file_id = f.id AND b.kind = 'torbox_remote'
         WHERE {only} ORDER BY t.season_num, t.episode_num, f.rowid"
    ))?;
    let rows = st.query_map([what], |r| {
        let titles: [Option<String>; 3] = [r.get(1)?, r.get(2)?, r.get(3)?];
        let bundle: (Option<String>, Option<i64>) = (r.get(6)?, r.get(7)?);
        Ok(Held {
            file_id: r.get(0)?,
            titles: titles.into_iter().flatten().collect(),
            name: r.get(4)?,
            here: r.get(5)?,
            bundle: bundle.0.zip(bundle.1).map(|(hash, id)| Bundle {
                hash,
                torrent: id as u64,
            }),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Library {
    /// Every file of a title, its seasons and episodes included.
    pub fn held_by(&self, title_id: &str) -> Result<Vec<Held>> {
        held(
            &*self.read()?,
            "?1 IN (t.id, t.parent_id, t.show_id)",
            title_id,
        )
    }

    /// Every file that came with this torrent and is still there.
    pub fn held_in(&self, hash: &str) -> Result<Vec<Held>> {
        held(&*self.read()?, "b.infohash = ?1 AND b.available = 1", hash)
    }

    /// Takes out files that can't be played any more, and those of the `titles` (with all
    /// that is in them) of which nothing is left. Where people are in one of them stays, for
    /// when it is added again.
    pub fn let_go(&self, files: &[String], titles: &[String]) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        for file in files {
            drop_file(&tx, file)?;
        }
        for title in titles {
            if get_title(&tx, title)?.is_some() && !title_available(&tx, title)? {
                forget(&tx, title)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Removes TorBox-only files for a deleted torrent (and any unwatched empty editions/titles)
    /// so deleting from TorBox doesn't leave dead `Unavailable` ghosts behind. Returns the ids
    /// of removed files.
    pub fn prune_torbox_torrent(&self, torrent_id: u64) -> Result<Vec<String>> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let file_ids: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT file_id FROM storage_locations
                 WHERE kind = 'torbox_remote' AND torbox_torrent_id = ?1",
            )?;
            let rows = st.query_map([torrent_id as i64], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut removed = Vec::new();
        for fid in file_ids {
            // The part of it that was fetched is no copy: the rest is gone.
            tx.execute(
                "DELETE FROM storage_locations
                 WHERE file_id = ?1 AND kind IN ('torbox_remote', 'managed_sparse_cache')",
                [&fid],
            )?;
            if drop_file(&tx, &fid)? {
                removed.push(fid);
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// The films of a torrent in the library: file id and identity.
    pub fn torbox_files(&self, torrent_id: u64) -> Result<Vec<(String, String)>> {
        let c = self.lock();
        let mut st = c.prepare(
            "SELECT DISTINCT f.id, f.identity_key FROM files f
             JOIN storage_locations l ON l.file_id = f.id
             WHERE l.kind = 'torbox_remote' AND l.torbox_torrent_id = ?1",
        )?;
        let rows = st.query_map([torrent_id as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Takes a file out that has no copy anywhere, and its edition and title when they are empty
/// then and nobody watched them. False when it has a copy.
fn drop_file(c: &Connection, file_id: &str) -> Result<bool> {
    let its = c
        .query_row(
            "SELECT e.id, e.title_id FROM files f JOIN editions e ON e.id = f.edition_id
             WHERE f.id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM storage_locations WHERE file_id = f.id AND available = 1)",
            [file_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((edition, title)) = its else {
        return Ok(false);
    };
    // An app may still have its page open: the id goes on to mean the title, in another copy.
    c.execute(
        "UPDATE v1_aliases SET file_id = NULL, edition_id = NULL WHERE file_id = ?1",
        [file_id],
    )?;
    c.execute("DELETE FROM files WHERE id = ?1", [file_id])?;
    c.execute(
        "DELETE FROM editions WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM files WHERE edition_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM watch_state WHERE edition_id = ?1)",
        [edition],
    )?;
    c.execute(
        "DELETE FROM titles WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM editions WHERE title_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM titles WHERE ?1 IN (parent_id, show_id))",
        [title],
    )?;
    Ok(true)
}

/// Takes a title that can't be played any more off the manager's list. Where people are in
/// it stays, for when it is added again; a title nobody watched goes for good.
fn forget(c: &Connection, title_id: &str) -> Result<()> {
    const ITS: &str = "SELECT id FROM titles WHERE ?1 IN (id, parent_id, show_id)";
    let watched: bool = c.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM watch_state WHERE title_id IN ({ITS}))"),
        [title_id],
        |r| r.get(0),
    )?;
    if !watched {
        c.execute("DELETE FROM titles WHERE id = ?1", params![title_id])?;
        return Ok(());
    }
    // An edition without files is what a new release takes over, progress and all.
    c.execute(
        &format!(
            "DELETE FROM files WHERE edition_id IN
                 (SELECT id FROM editions WHERE title_id IN ({ITS}))"
        ),
        [title_id],
    )?;
    c.execute("UPDATE titles SET forgotten = 1 WHERE id = ?1", [title_id])?;
    Ok(())
}
