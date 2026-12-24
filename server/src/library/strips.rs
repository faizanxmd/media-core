//! Which files still need their scrub pictures.

use super::model::StorageKind;
use super::store::{get_file, locations_of};
use super::{Error, Library, Result};
use crate::pictures::unfinished;
use crate::playing::films::Place;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::Path;

/// A file waiting for its scrub strip, and where its bytes can be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbJob {
    pub file_id: String,
    /// The library copy when there is one, else the file at TorBox.
    pub place: Place,
}

impl Library {
    /// How many seek thumbnails exist for a file.
    pub fn set_thumb_count(&self, file_id: &str, count: i64) -> Result<()> {
        let n = self.lock().execute(
            "UPDATE files SET thumb_count = ?2 WHERE id = ?1",
            params![file_id, count.max(0)],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("file {file_id}")));
        }
        Ok(())
    }

    /// Changes with every picture added to a strip still being made.
    pub(super) fn strips_version(&self) -> u64 {
        let dir = self.path().and_then(Path::parent);
        let parts = dir.map_or_else(Vec::new, unfinished::files);
        let sizes = parts.iter().filter_map(|p| p.metadata().ok());
        sizes.map(|m| m.len()).sum()
    }

    /// How many pictures there are of the strips still being made, by file.
    pub(super) fn strips_so_far(&self) -> HashMap<String, i64> {
        let dir = self.path().and_then(Path::parent);
        let parts = dir.map_or_else(Vec::new, unfinished::all);
        let shown = parts.into_iter().filter(|p| p.pictures > 0);
        shown.map(|p| (p.file_id, p.pictures as i64)).collect()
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
    Ok(disk.or(cloud).map(|place| ThumbJob { file_id: id, place }))
}
