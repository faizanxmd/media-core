//! The films opened lately, as parsed, so that opening one again reads nothing.

use crate::playing::films::Place;
use crate::playing::media::{Manifest, Media, SideFile};
use shared::bytes::{ByteSource, FileSource, Source};
use shared::{Error, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

/// `<stem>.mc.<label>.m4a` or `.mp4` beside `film`, sorted by name.
pub fn sidecars(film: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (film.parent(), film.file_stem().and_then(|s| s.to_str())) else {
        return Vec::new();
    };
    let prefix = format!("{stem}.mc.");
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink()))
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            name.starts_with(&prefix)
                && name.len() > prefix.len() + ext.len() + 1
                && (ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("mp4"))
        })
        .collect();
    out.sort();
    out
}

/// The label of a sidecar: `Film.mc.en.stereo.m4a` → `en.stereo`.
fn label(film: &Path, side: &Path) -> String {
    let stem = film.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let name = side.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    name.strip_prefix(stem)
        .and_then(|r| r.strip_prefix(".mc."))
        .unwrap_or("")
        .to_string()
}

/// Unix identity catches atomic replacement, and change time catches rewrites
/// even when an importer restores the original modification time.
#[derive(Clone, PartialEq, Eq, Debug)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path)?;
        Ok(Self {
            len: m.len(),
            modified: m.modified().ok(),
            #[cfg(unix)]
            identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
        })
    }
}

/// One exact version of a film: where it is and, on this disk, the state of its files.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Key {
    place: Place,
    /// The film's own file, then its sidecars.
    files: Vec<(PathBuf, FileStamp)>,
}

impl Key {
    pub fn of(place: &Place) -> Result<Key> {
        let mut files = Vec::new();
        if let Place::Disk(film) = place {
            for p in std::iter::once(film.clone()).chain(sidecars(film)) {
                let stamp = FileStamp::read(&p)?;
                files.push((p, stamp));
            }
        }
        Ok(Key {
            place: place.clone(),
            files,
        })
    }

    fn side_files(&self) -> Vec<SideFile> {
        let mut files = self.files.iter().map(|f| f.0.as_path());
        let Some(film) = files.next() else {
            return Vec::new();
        };
        files
            .filter_map(|p| {
                Some(SideFile {
                    label: label(film, p),
                    src: Arc::new(FileSource::open(p.to_str()?).ok()?),
                })
            })
            .collect()
    }
}

/// How an open was served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warmth {
    /// Forked from the film as parsed earlier: nothing read.
    Forked,
    /// Parsed from scratch.
    Cold,
}

impl Warmth {
    pub fn name(self) -> &'static str {
        match self {
            Warmth::Forked => "forked",
            Warmth::Cold => "cold",
        }
    }
}

/// Stands in for the file under a parsed film no one streams from: holds no file, no
/// connection and no memory, and every read fails.
struct Detached;

impl ByteSource for Detached {
    fn len(&self) -> Option<u64> {
        None
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize> {
        Err(Error::Cancelled)
    }
}

/// Recently opened films as parsed, wherever they are, least recently used dropped first.
/// Every later open of the same film forks the parsed one onto its own opened file, so
/// neither Play after a page's warm-up, a reconnect nor a second viewer reads the header and
/// index again.
pub struct Shelf {
    /// The films, and the clock for when each was last used.
    films: Mutex<(Vec<Parsed>, u64)>,
    cap: usize,
}

struct Parsed {
    key: Key,
    film: Media,
    used: u64,
}

impl Shelf {
    pub fn new(cap: usize) -> Shelf {
        Shelf {
            films: Mutex::new((Vec::new(), 0)),
            cap: cap.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, (Vec<Parsed>, u64)> {
        self.films.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The film `key` names, reading `main`, its file opened after `key` was made: forked
    /// from the film as parsed before, else parsed now (and kept for next time).
    pub fn take(&self, key: Key, main: Source) -> Result<(Media, Warmth)> {
        let sides = key.side_files();
        {
            let mut g = self.lock();
            let (films, clock) = &mut *g;
            *clock += 1;
            if let Some(p) = films.iter_mut().find(|p| p.key == key) {
                p.used = *clock;
                let side = |file: &str| {
                    let f = sides.iter().find(|s| s.label == file)?;
                    Some(f.src.clone())
                };
                if let Some(m) = p.film.fork_onto(main.clone(), side) {
                    return Ok((m, Warmth::Forked));
                }
            }
        }
        // Parsing happens outside the lock: other films stay quick to open meanwhile.
        let media = Media::open(main, &sides)?;
        if let Some(film) = media.fork_onto(Arc::new(Detached), |_| Some(Arc::new(Detached))) {
            let mut g = self.lock();
            let (films, clock) = &mut *g;
            *clock += 1;
            // The newest version of a film's file wins.
            films.retain(|p| p.key.place != key.place);
            if films.len() >= self.cap {
                let oldest = films.iter().enumerate().min_by_key(|(_, p)| p.used);
                if let Some(i) = oldest.map(|(i, _)| i) {
                    films.swap_remove(i);
                }
            }
            films.push(Parsed {
                key,
                film,
                used: *clock,
            });
        }
        Ok((media, Warmth::Cold))
    }

    /// The details of the film `key` names, when it's here.
    pub fn manifest(&self, key: &Key) -> Option<Arc<Manifest>> {
        let g = self.lock();
        let p = g.0.iter().find(|p| p.key == *key)?;
        Some(p.film.manifest.clone())
    }

    pub fn has(&self, key: &Key) -> bool {
        self.manifest(key).is_some()
    }

    /// Films here right now.
    pub fn len(&self) -> usize {
        self.lock().0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::media::TrackId;
    use shared::Us;

    fn clip(name: &str) -> Source {
        let p = format!("{}/../shared/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
        Arc::new(FileSource::open(&p).unwrap())
    }

    fn torbox(file: u64) -> Key {
        Key::of(&Place::TorBox { torrent: 1, file }).unwrap()
    }

    fn packets(m: &mut Media, n: usize) -> Vec<(TrackId, Us, usize)> {
        (0..n)
            .map_while(|_| m.read().ok())
            .map(|p| (p.track, p.pts, p.data.len()))
            .collect()
    }

    #[test]
    fn a_film_is_parsed_once_and_forked_onto_each_new_connection() {
        for name in ["clip.mkv", "clip.mp4"] {
            let shelf = Shelf::new(4);
            let (mut first, w) = shelf.take(torbox(1), clip(name)).unwrap();
            assert_eq!(w, Warmth::Cold, "{name}");
            // The first connection is gone: the next open forks onto its own.
            let (mut again, w) = shelf.take(torbox(1), clip(name)).unwrap();
            assert_eq!(w, Warmth::Forked, "{name}");
            assert!(Arc::ptr_eq(&first.manifest, &again.manifest));
            assert_eq!(packets(&mut first, 200), packets(&mut again, 200), "{name}");
            // And it seeks like the film opened afresh.
            let to = Us::from_secs(1);
            first.seek(to).unwrap();
            again.seek(to).unwrap();
            assert_eq!(packets(&mut first, 50), packets(&mut again, 50), "{name}");
        }
    }

    /// A deleted film's space comes back at once: nothing here keeps its file open.
    #[test]
    fn the_shelf_holds_no_file_open() {
        let shelf = Shelf::new(4);
        let src = clip("clip.mkv");
        let file = Arc::downgrade(&src);
        let (film, _) = shelf.take(torbox(1), src).unwrap();
        assert!(file.upgrade().is_some());
        drop(film);
        assert!(shelf.has(&torbox(1)) && file.upgrade().is_none());
    }

    #[test]
    fn films_past_the_cap_drop_the_least_recently_used() {
        let shelf = Shelf::new(2);
        for film in [1, 2, 1, 3] {
            shelf.take(torbox(film), clip("clip.mkv")).unwrap();
        }
        assert!(shelf.has(&torbox(1)) && shelf.has(&torbox(3)) && !shelf.has(&torbox(2)));
    }
}
