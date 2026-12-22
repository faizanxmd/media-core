//! The people of the household (`profiles.json`). How far each one is in what they watch is in
//! the library's database (`progress`).

use super::Library;
use crate::disk::save_whole;
use shared::json::{self, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// The profile that is always there.
pub const DEFAULT_ID: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub default: bool,
}

impl Profile {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("name", self.name.as_str());
        v.push("default", self.default);
        v
    }
}

pub struct Profiles {
    state: Option<PathBuf>,
    /// `profiles.json` was there but not all of it could be read: never write over it.
    readonly: bool,
    list: Mutex<Vec<Profile>>,
    library: Arc<Library>,
}

impl Profiles {
    pub fn load(state: Option<&Path>, library: Arc<Library>) -> Profiles {
        let path = state.map(|dir| dir.join("profiles.json"));
        let (mut list, whole) = match path.as_deref().map(read) {
            Some(Ok(read)) => read,
            Some(Err(why)) => {
                eprintln!("core-engine: {why}; profile changes will not be saved");
                (vec![], false)
            }
            None => (vec![], true),
        };
        if list.iter().all(|p| p.id != DEFAULT_ID) {
            let first = Profile {
                id: DEFAULT_ID.into(),
                name: "Default".into(),
                default: true,
            };
            list.insert(0, first);
        }
        Profiles {
            state: state.map(Path::to_path_buf),
            readonly: !whole,
            list: Mutex::new(list),
            library,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Profile>> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn list(&self) -> Vec<Profile> {
        self.lock().clone()
    }

    /// The id of the profile a request names (none: the default one), if it still exists.
    pub fn resolve_id(&self, id: Option<&str>) -> Option<String> {
        let id = id.map(str::trim).filter(|s| !s.is_empty());
        let id = id.unwrap_or(DEFAULT_ID);
        let known = self.lock().iter().any(|p| p.id == id);
        known.then(|| id.to_string())
    }

    pub fn create(&self, name: &str) -> Result<Profile, (u16, String)> {
        let name = clean_name(name).map_err(|e| (400, e))?;
        let mut now = self.lock();
        if now.len() >= 12 {
            return Err((400, "too many profiles".into()));
        }
        // Names can be reused. A late upload must never follow a reused name.
        let id = format!("p-{}", crate::doors::auth::rand_hex(16));
        let profile = Profile {
            id,
            name,
            default: false,
        };
        let mut list = now.clone();
        list.push(profile.clone());
        self.save(&list)?;
        *now = list;
        Ok(profile)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Profile, (u16, String)> {
        let name = clean_name(name).map_err(|e| (400, e))?;
        let mut now = self.lock();
        let mut list = now.clone();
        let Some(p) = list.iter_mut().find(|p| p.id == id) else {
            return Err((404, "profile not found".into()));
        };
        p.name = name;
        let out = p.clone();
        self.save(&list)?;
        *now = list;
        Ok(out)
    }

    /// Runs `write` while the profile exists: nobody can delete it meanwhile, so what it
    /// writes never outlives its owner.
    pub(crate) fn with_viewer<T>(&self, id: &str, write: impl FnOnce() -> T) -> Option<T> {
        let now = self.lock();
        now.iter().any(|p| p.id == id).then(write)
    }

    pub fn delete(&self, id: &str) -> Result<(), (u16, String)> {
        if id == DEFAULT_ID {
            return Err((400, "cannot delete the default profile".into()));
        }
        let mut now = self.lock();
        let mut list = now.clone();
        list.retain(|p| p.id != id);
        if list.len() == now.len() {
            return Err((404, "profile not found".into()));
        }
        if self.state.is_some() && self.library.path().is_none() {
            return Err((503, "Library storage unavailable".into()));
        }
        self.library.delete_history(id, || self.save(&list))?;
        *now = list;
        Ok(())
    }

    fn save(&self, list: &[Profile]) -> Result<(), (u16, String)> {
        if self.readonly {
            return Err((
                503,
                "profiles.json is damaged; refusing to overwrite".into(),
            ));
        }
        let Some(dir) = &self.state else {
            return Ok(());
        };
        let arr = Value::Arr(list.iter().map(Profile::to_json).collect());
        save_whole(&dir.join("profiles.json"), arr.to_json().as_bytes())
            .map_err(|e| (500, format!("Cannot save profiles: {e}")))
    }
}

/// The profiles saved there, and whether that is all of them.
fn read(path: &Path) -> Result<(Vec<Profile>, bool), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], true)),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    let Ok(Value::Arr(saved)) = json::parse(&text) else {
        return Err(format!("{} is damaged", path.display()));
    };
    let mut list: Vec<Profile> = Vec::with_capacity(saved.len());
    for p in &saved {
        let (id, name) = (p.s("id").trim(), p.s("name").trim());
        if valid_id(id) && !name.is_empty() && list.iter().all(|p| p.id != id) {
            list.push(Profile {
                id: id.to_string(),
                name: name.to_string(),
                default: id == DEFAULT_ID,
            });
        }
    }
    let whole = list.len() == saved.len();
    Ok((list, whole))
}

fn clean_name(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("name is required".into());
    }
    if s.chars().count() > 32 {
        return Err("name is too long".into());
    }
    Ok(s.to_string())
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Report;

    #[test]
    fn a_change_that_cannot_be_saved_changes_nothing() {
        let dir = std::env::temp_dir().join(crate::doors::auth::rand_hex(12));
        let library = Arc::new(Library::open(&dir.join("v2")).unwrap());
        let load = || Profiles::load(Some(&dir), library.clone());
        let ps = load();
        let river = ps.create("River").unwrap();
        assert!(ps.delete(DEFAULT_ID).is_err());
        ps.rename(DEFAULT_ID, "Main").unwrap();

        let torrent = crate::torbox::Torrent {
            id: 1,
            name: "Copper.Sky.2022.mkv".into(),
            hash: "ab".into(),
            size: 9 << 30,
            progress: 1.0,
            state: "cached".into(),
            cached: true,
            ready: true,
            files: vec![crate::torbox::TorrentFile {
                id: 2,
                name: "Copper.Sky.2022.mkv".into(),
                short_name: "Copper.Sky.2022.mkv".into(),
                size: 9 << 30,
                is_video: true,
            }],
        };
        library
            .sync_torbox_torrents(&[torrent], &Default::default())
            .unwrap();
        let half = Report {
            pos_ms: 45_000,
            dur_ms: 100_000,
            ..Report::default()
        };
        library.report_progress(&river.id, "tb_1_2", &half).unwrap();
        let place = || library.latest_progress("tb_1_2").unwrap().map(|p| p.pos_ms);

        // A folder where the file goes: it can't be written.
        let before = ps.list();
        let file = dir.join("profiles.json");
        let saved = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(ps.create("Lake").is_err());
        assert!(ps.rename(&river.id, "Sky").is_err());
        assert!(ps.delete(&river.id).is_err());
        assert_eq!(ps.list(), before);
        assert_eq!(place(), Some(45_000));

        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, saved).unwrap();
        let ps = load();
        assert_eq!(ps.list(), before);
        ps.delete(&river.id).unwrap();
        assert_eq!(ps.list().len(), 1);
        assert_eq!(place(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
