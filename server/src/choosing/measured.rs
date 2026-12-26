//! File observations survive a restart. Keep the same six-hour lifetime as a running server.
//! A torrent can contain a whole season, so the filename is part of the key.

use super::looking::{lock, Look, Spot};
use crate::disk::{read_map, save_whole};
use shared::json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

const LIFE: i64 = 6 * 3600;
const LIMIT: usize = 512;

#[derive(Default)]
pub(super) struct Measured {
    path: Option<PathBuf>,
    entries: Mutex<HashMap<String, (Look, i64)>>,
    writing: Mutex<()>,
}

fn key(hash: &str, filename: &str) -> String {
    format!("{hash}:{filename}")
}

impl Measured {
    pub fn open(path: Option<PathBuf>) -> Self {
        let mut entries = HashMap::new();
        let now = crate::unix_now();
        if let Some(file) = &path {
            for (key, row) in read_map(file) {
                let at = row.n("saved") as i64;
                if !(0..LIFE).contains(&(now.saturating_sub(at))) {
                    continue;
                }
                let Some(media) = row.get("media").filter(|m| m.n("dar") > 0.0) else {
                    continue;
                };
                let spot = (row.n("ratio") > 0.0).then(|| Spot {
                    ratio: row.n("ratio"),
                    at: row.n("second") as u64,
                });
                let look = Look {
                    media: Some(media.clone()),
                    spot,
                    tried_spot: spot.is_some(),
                };
                entries.insert(key, (look, at));
                if entries.len() >= LIMIT {
                    break;
                }
            }
        }
        Self {
            path,
            entries: Mutex::new(entries),
            ..Self::default()
        }
    }

    pub fn get(&self, hash: &str, filename: &str) -> Option<Look> {
        let entries = lock(&self.entries);
        let (look, at) = entries.get(&key(hash, filename))?;
        (crate::unix_now().saturating_sub(*at) < LIFE).then(|| look.clone())
    }

    pub fn put(&self, hash: &str, filename: &str, look: Look) {
        let now = crate::unix_now();
        let mut entries = lock(&self.entries);
        entries.retain(|_, (_, at)| now.saturating_sub(*at) < LIFE);
        let id = key(hash, filename);
        if let Some((prior, _)) = entries.get_mut(&id) {
            if look.media.is_none() || prior.spot.is_some() {
                prior.tried_spot |= look.tried_spot;
                return;
            }
        }
        entries.insert(id, (look, now));
        if entries.len() > LIMIT {
            if let Some(old) = entries
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(id, _)| id.clone())
            {
                entries.remove(&old);
            }
        }
    }

    /// Serialize writers, but never hold the lookup lock during disk I/O.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let _writer = lock(&self.writing);
        let mut data = Value::obj();
        for (key, (look, at)) in lock(&self.entries).iter() {
            let Some(media) = &look.media else { continue };
            let mut row = Value::obj();
            row.push("saved", *at);
            row.push("media", media.clone());
            if let Some(spot) = look.spot {
                row.push("ratio", spot.ratio);
                row.push("second", spot.at);
            }
            data.push(key, row);
        }
        // A full or read-only disk mustn't prevent a release search.
        let _ = save_whole(path, data.to_json().as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurements_survive_restart_only_for_the_same_file_and_within_their_lifetime() {
        let dir = std::env::temp_dir().join(format!("mc-look-{}", std::process::id()));
        let path = dir.join("looks.json");
        let cache = Measured::open(Some(path.clone()));
        let mut media = Value::obj();
        media.push("dar", 1.778);
        let sample = Spot {
            ratio: 2.39,
            at: 600,
        };
        let look = Look {
            media: Some(media),
            spot: Some(sample),
            tried_spot: true,
        };
        cache.put("abc", "one.mkv", look);
        cache.put("abc", "one.mkv", Look::default());
        cache.put("xyz", "bad.mkv", Look::default());
        cache.save();
        let reopened = Measured::open(Some(path.clone()));
        let read = reopened.get("abc", "one.mkv").unwrap();
        assert_eq!(read.spot, Some(sample));
        assert_eq!(read.media.unwrap().n("dar"), 1.778);
        assert!(reopened.get("abc", "two.mkv").is_none());
        assert!(reopened.get("xyz", "bad.mkv").is_none());
        std::fs::write(&path, r#"{"abc:one.mkv":{"saved":1,"media":{"dar":1.78}}}"#).unwrap();
        assert!(Measured::open(Some(path.clone()))
            .get("abc", "one.mkv")
            .is_none());
        std::fs::write(&path, "{").unwrap();
        assert!(Measured::open(Some(path)).get("abc", "one.mkv").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
