//! Every film opens here, wherever its bytes are. Playing, copying, warming a page and making
//! scrub pictures all ask in the same words; only `App::open` knows a file on this disk from
//! one at TorBox.

use crate::app::{is_item_id, App};
use crate::library::folder::path_id;
use crate::library::{Found, Library, StorageKind};
use crate::torbox;
use shared::bytes::{FileSource, Source, Who};
use shared::container::IndexedKeyframe;
use shared::{Error, Result, Us};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use streaming::{KeyPicture, OpenFilm};

/// Where a film's bytes are.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    /// A file in the library, by its real path.
    Disk(PathBuf),
    TorBox {
        torrent: u64,
        file: u64,
    },
}

impl Place {
    pub fn is_torbox(&self) -> bool {
        matches!(self, Place::TorBox { .. })
    }
}

/// A film, and what to call it.
#[derive(Clone, Debug)]
pub struct Film {
    pub place: Place,
    /// What the playback gate knows it by: a library file's path inside the library, a TorBox
    /// file's v2 file id.
    pub key: String,
    /// A name a person can read.
    pub label: String,
    /// Its file's name.
    pub name: String,
    /// A TorBox file's v2 file id, once the library knows it.
    pub file_id: Option<String>,
}

/// A film's bytes, open.
pub struct Bytes {
    pub src: Source,
    /// The part of a TorBox film that is on this disk (None with the cache off).
    pub stored: Option<Stored>,
}

#[derive(Clone)]
pub struct Stored {
    pub file: Arc<OpenFilm>,
    /// Its name on disk.
    pub key: String,
}

impl Stored {
    /// Passes on what the film's index says: where its key pictures are.
    /// `scrub_pictures`: those on the scrub bar are still to be made.
    pub fn indexed(&self, index: &[IndexedKeyframe], length: Option<Us>, scrub_pictures: bool) {
        let seconds = |t: Us| t.0 as f64 / 1e6;
        let pictures = index.iter().map(|k| KeyPicture {
            at: seconds(k.time),
            head: k.head,
            byte: k.at,
        });
        if let Some(length) = length {
            let length = seconds(length);
            self.file
                .set_index(pictures.collect(), length, scrub_pictures);
        }
    }
}

/// Tells the library how much of a TorBox film this disk holds, once its reader is done.
pub struct StoredNote {
    library: Arc<Library>,
    file_id: String,
    stored: Stored,
}

impl Drop for StoredNote {
    fn drop(&mut self) {
        let held = self.stored.file.coverage().cached_bytes as i64;
        let _ = self
            .library
            .upsert_sparse_cache(&self.file_id, &self.stored.key, held);
    }
}

impl App {
    /// Where to play the film `what` names from: an id (`place_of_id`), or a path inside the
    /// library. The id of a deleted copy means the title's other copy: an app may have had it
    /// open before.
    pub fn place(&self, what: &str) -> Result<Place> {
        let id = what.trim_start_matches('/');
        let other = || self.library.other_copy(id).ok().flatten();
        match self.place_of_id(id).or_else(|| self.place_of_id(&other()?)) {
            Some(p) => Ok(p),
            None => self.in_library(what).map(Place::Disk),
        }
    }

    /// Where the film with this id is. A copy in the library goes before the same film at
    /// TorBox, except when TorBox's is asked for by its exact place (`torbox/1/2`).
    pub fn place_of_id(&self, id: &str) -> Option<Place> {
        let on_disk = |rel: &str| self.in_library(rel).ok().map(Place::Disk);
        let find = || self.library.by_app_id(id).ok().flatten();
        let mut known = if id.contains('/') { None } else { find() };
        if is_item_id(id) {
            self.look_for_changes();
            let playable = |f: &Found| f.locations.iter().any(|l| l.available);
            // Perhaps it was only just added to the folder.
            if !known.as_ref().is_some_and(playable) && self.look_again() {
                known = find();
            }
        }
        let here = || {
            known
                .iter()
                .flat_map(|r| &r.locations)
                .filter(|l| l.available)
        };
        if let Some(rel) = here()
            .filter(|l| l.kind == StorageKind::LocalPermanent)
            .find_map(|l| l.rel_path.as_deref())
        {
            return on_disk(rel);
        }
        here()
            .filter(|l| l.kind == StorageKind::TorBoxRemote)
            .find_map(|l| Some((l.torbox_torrent_id? as u64, l.torbox_file_id? as u64)))
            .or_else(|| torbox::parse_stream_path(id))
            .map(|(torrent, file)| Place::TorBox { torrent, file })
    }

    fn in_library(&self, rel: &str) -> Result<PathBuf> {
        let root = self.root.canonicalize();
        let root = root.map_err(|_| Error::Refused("the library isn't there".into()))?;
        resolve(&root, rel)
    }

    /// What the film there is called.
    pub fn film(&self, place: Place) -> Film {
        match &place {
            Place::Disk(path) => {
                let root = self.root.canonicalize().unwrap_or_default();
                let key = path
                    .strip_prefix(&root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let name = key.rsplit('/').next().unwrap_or("").to_string();
                let known = self.library.by_app_id(&path_id(&key)).ok().flatten();
                let label = known
                    .map(|f| f.title.title)
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| name.clone());
                Film {
                    place,
                    key,
                    label,
                    name,
                    file_id: None,
                }
            }
            &Place::TorBox { torrent, file } => {
                match self.library.cloud_file(torrent, file).ok().flatten() {
                    Some(f) => Film {
                        place,
                        key: f.file_id.clone(),
                        label: f.label,
                        name: f.filename,
                        file_id: Some(f.file_id),
                    },
                    None => {
                        let name = self
                            .torbox
                            .as_ref()
                            .and_then(|tb| tb.file(torrent, file))
                            .map(|(_, name)| name)
                            .unwrap_or_default();
                        Film {
                            place,
                            key: torbox::stream_key(torrent, file),
                            label: name.clone(),
                            name,
                            file_id: None,
                        }
                    }
                }
            }
        }
    }

    /// Opens the film's bytes. `who` reads them says how badly they are wanted, for a film
    /// that still has to come from TorBox.
    pub fn open(&self, place: &Place, who: Who) -> Result<Bytes> {
        match place {
            Place::Disk(path) => {
                let path = path
                    .to_str()
                    .ok_or_else(|| Error::Refused("the file's name isn't UTF-8".into()))?;
                Ok(Bytes {
                    src: Arc::new(FileSource::open(path)?),
                    stored: None,
                })
            }
            &Place::TorBox { torrent, file } => {
                let torbox = self.torbox.as_ref();
                let torbox =
                    torbox.ok_or_else(|| Error::Refused("TorBox is not configured".into()))?;
                // Also known while TorBox can't be reached.
                let known = self.library.torbox_identity(torrent, file).ok().flatten();
                let known = known.as_deref().and_then(torbox::Identity::of);
                torbox.open(torrent, file, known, who)
            }
        }
    }

    /// To drop when a reader of `film` is done. None when there is nothing to tell.
    pub fn stored_note(&self, film: &Film, bytes: &Bytes) -> Option<StoredNote> {
        Some(StoredNote {
            library: self.library.clone(),
            file_id: film.file_id.clone()?,
            stored: bytes.stored.clone()?,
        })
    }
}

/// The file `asked` names under `root`, refusing anything that would leave it: `..`, an
/// absolute path, or a link pointing outside.
pub fn resolve(root: &Path, asked: &str) -> Result<PathBuf> {
    let refuse = || Error::Refused("no such file".into());
    if asked.contains('\0') || asked.contains('\\') {
        return Err(refuse());
    }
    let mut p = root.to_path_buf();
    for c in Path::new(asked.trim_start_matches('/')).components() {
        match c {
            Component::Normal(n) => p.push(n),
            Component::CurDir => {}
            _ => return Err(refuse()),
        }
    }
    let real = p.canonicalize().map_err(|_| refuse())?;
    if !real.starts_with(root) || !real.is_file() {
        return Err(refuse());
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_the_root() {
        let dir = std::env::temp_dir().join(format!("core-engine-resolve-{}", std::process::id()));
        let root = dir.join("lib");
        std::fs::create_dir_all(root.join("Movies")).unwrap();
        std::fs::write(root.join("Movies/a.mkv"), b"x").unwrap();
        std::fs::write(dir.join("secret.txt"), b"x").unwrap();
        let root = root.canonicalize().unwrap();
        assert!(resolve(&root, "Movies/a.mkv").is_ok());
        assert!(resolve(&root, "/Movies/./a.mkv").is_ok());
        for bad in [
            "../secret.txt",
            "Movies/../../secret.txt",
            "Movies",
            "Movies/missing.mkv",
            "Movies/a.mkv\0",
            "..\\secret.txt",
        ] {
            assert!(
                matches!(resolve(&root, bad), Err(Error::Refused(_))),
                "{bad:?}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.txt"), root.join("link.mkv")).unwrap();
            assert!(resolve(&root, "link.mkv").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
