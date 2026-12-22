//! The profiles of the household: who there is, and each one's watch progress. The progress is
//! in the library database; the old files (`watch.json` for `"default"`, `watch-<id>.json` for
//! the others) are only read to bring theirs in, or used when there is no database.

use crate::json::{self, Value};
use crate::library::old_watch::{write_atomic, Watch};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Built-in primary profile id (backed by `<state>/watch.json`).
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

struct Inner {
    list: Vec<Profile>,
    watches: BTreeMap<String, Arc<Watch>>,
}

pub struct Profiles {
    state: Option<PathBuf>,
    readonly: bool,
    inner: Mutex<Inner>,
    /// The v2 library, where progress lives once the server has opened it: `watch_for`
    /// reads from it.
    library: std::sync::OnceLock<Arc<crate::library::Library>>,
}

impl Profiles {
    pub fn load(state: Option<&Path>, default_watch: Arc<Watch>) -> Profiles {
        let mut list = vec![Profile {
            id: DEFAULT_ID.into(),
            name: "Default".into(),
            default: true,
        }];
        let mut watches = BTreeMap::new();
        watches.insert(DEFAULT_ID.into(), default_watch.clone());
        let mut readonly = false;

        if let Some(dir) = state {
            let path = dir.join("profiles.json");
            match std::fs::read_to_string(&path) {
                Ok(text) => match json::parse(&text) {
                    Ok(Value::Arr(items)) => {
                        list.clear();
                        for it in items {
                            let id = it.s("id").trim().to_string();
                            let name = it.s("name").trim().to_string();
                            if id.is_empty() || name.is_empty() || !valid_id(&id) {
                                readonly = true;
                                continue;
                            }
                            if list.iter().any(|p| p.id == id) {
                                readonly = true;
                                continue;
                            }
                            let is_def = id == DEFAULT_ID;
                            if !is_def {
                                let w =
                                    Arc::new(Watch::load(&dir.join(format!("watch-{id}.json"))));
                                watches.insert(id.clone(), w);
                            }
                            list.push(Profile {
                                id,
                                name,
                                default: is_def,
                            });
                        }
                        if !list.iter().any(|p| p.id == DEFAULT_ID) {
                            list.insert(
                                0,
                                Profile {
                                    id: DEFAULT_ID.into(),
                                    name: "Default".into(),
                                    default: true,
                                },
                            );
                        }
                    }
                    _ => {
                        eprintln!(
                            "core-engine: {} is damaged; profile changes will not be saved",
                            path.display()
                        );
                        readonly = true;
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!(
                        "core-engine: reading {}: {e}; profile changes will not be saved",
                        path.display()
                    );
                    readonly = true;
                }
            }
        }

        Profiles {
            state: state.map(Path::to_path_buf),
            readonly,
            inner: Mutex::new(Inner { list, watches }),
            library: std::sync::OnceLock::new(),
        }
    }

    /// From now on progress is read from the v2 library (`watch_for`); the v1 files stay as
    /// they were loaded.
    pub fn attach_library(&self, library: Arc<crate::library::Library>) {
        let _ = self.library.set(library);
    }

    pub fn list(&self) -> Vec<Profile> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .list
            .clone()
    }

    /// A profile's progress (an unknown profile reads as the default one): from the v2
    /// library once attached, keyed by v1 id and read only; else the v1 store.
    /// Mutations must resolve the exact viewer.
    pub fn watch_for(&self, id: Option<&str>) -> Arc<Watch> {
        if let Some(lib) = self.library.get() {
            let id = self
                .resolve_id(id)
                .unwrap_or_else(|| DEFAULT_ID.to_string());
            return Arc::new(Watch::view(lib.v1_watch_states(&id).unwrap_or_default()));
        }
        self.resolve(id)
            .unwrap_or_else(|| self.resolve(None).unwrap())
    }

    pub fn resolve(&self, id: Option<&str>) -> Option<Arc<Watch>> {
        let id = id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ID);
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .watches
            .get(id)
            .cloned()
    }

    /// The id of the profile a request names (none: the default one), if it still exists.
    pub fn resolve_id(&self, id: Option<&str>) -> Option<String> {
        let id = id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ID);
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .watches
            .contains_key(id)
            .then(|| id.to_string())
    }

    /// Every profile's id and its v1 progress (as loaded from `watch.json` / `watch-<id>.json`).
    pub fn v1_watches(&self) -> Vec<(String, Arc<Watch>)> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .watches
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn create(&self, name: &str) -> Result<Profile, (u16, String)> {
        let name = clean_name(name).map_err(|e| (400, e))?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.list.len() >= 12 {
            return Err((400, "too many profiles".into()));
        }
        // Names can be reused. A late upload must never follow a reused name.
        let id = format!("p-{}", crate::doors::auth::rand_hex(16));
        let profile = Profile {
            id: id.clone(),
            name,
            default: false,
        };
        let mut list = g.list.clone();
        list.push(profile.clone());
        self.save(&list)?;
        let w = self.state.as_ref().map_or_else(Watch::memory, |dir| {
            Watch::load(&dir.join(format!("watch-{id}.json")))
        });
        g.watches.insert(id, Arc::new(w));
        g.list = list;
        Ok(profile)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Profile, (u16, String)> {
        let name = clean_name(name).map_err(|e| (400, e))?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut list = g.list.clone();
        let Some(p) = list.iter_mut().find(|p| p.id == id) else {
            return Err((404, "profile not found".into()));
        };
        p.name = name;
        let out = p.clone();
        self.save(&list)?;
        g.list = list;
        Ok(out)
    }

    /// Keep deletion serialized with the actual database write, including retries.
    pub(crate) fn with_viewer<T>(&self, id: &str, write: impl FnOnce() -> T) -> Option<T> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.watches.contains_key(id).then(write)
    }

    pub fn delete(&self, id: &str) -> Result<(), (u16, String)> {
        if id == DEFAULT_ID {
            return Err((400, "cannot delete the default profile".into()));
        }
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut list = g.list.clone();
        list.retain(|p| p.id != id);
        if list.len() == g.list.len() {
            return Err((404, "profile not found".into()));
        }
        if let Some(lib) = self.library.get() {
            if self.state.is_some() && lib.path().is_none() {
                return Err((503, "Library storage unavailable".into()));
            }
            lib.delete_profile_history(id, || self.save(&list))?;
        } else {
            self.save(&list)?;
        }
        g.list = list;
        if let Some(w) = g.watches.remove(id) {
            w.invalidate();
        }
        if let Some(dir) = self.state.as_ref().filter(|_| self.library.get().is_none()) {
            if let Err(e) = std::fs::remove_file(dir.join(format!("watch-{id}.json"))) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("core-engine: cleaning up deleted profile {id}: {e}");
                }
            }
        }
        Ok(())
    }

    pub fn flush_if_due(&self) {
        for w in self.all_watches() {
            w.flush_if_due();
        }
    }

    pub fn flush_all(&self) {
        for w in self.all_watches() {
            w.flush();
        }
    }

    /// Most recently updated watch state for `id` across all profiles (for admin Now Playing).
    pub fn latest_watch(&self, id: &str) -> Option<crate::library::old_watch::WState> {
        self.all_watches()
            .into_iter()
            .filter_map(|w| w.get(id))
            .max_by(|a, b| a.at.total_cmp(&b.at))
    }

    fn all_watches(&self) -> Vec<Arc<Watch>> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .watches
            .values()
            .cloned()
            .collect()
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
        write_atomic(&dir.join("profiles.json"), arr.to_json().as_bytes())
            .map_err(|e| (500, format!("Cannot save profiles: {e}")))
    }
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

    #[test]
    fn failed_profile_edits_leave_memory_and_history_intact() {
        let dir = std::env::temp_dir().join(crate::doors::auth::rand_hex(12));
        let load = || Profiles::load(Some(&dir), Arc::new(Watch::memory()));
        let ps = load();
        let p = ps.create("River").unwrap();
        let watch = ps.watch_for(Some(&p.id));
        watch.progress("film", 45000, 100000, false, 0.0);
        watch.flush();
        let before = ps.list();
        std::fs::create_dir(dir.join("profiles.json.tmp")).unwrap();
        assert!(ps.create("Lake").is_err());
        assert!(ps.rename(&p.id, "Sky").is_err());
        assert!(ps.delete(&p.id).is_err());
        assert_eq!(ps.list(), before);
        assert_eq!(watch.get("film").unwrap().pos, 45000);
        let reopened = load();
        assert_eq!(reopened.list(), before);
        assert_eq!(
            reopened.watch_for(Some(&p.id)).get("film").unwrap().pos,
            45000
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn profiles_isolate_watch_progress_and_persist() {
        let dir = std::env::temp_dir().join(format!("mc-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let def = Arc::new(Watch::load(&dir.join("watch.json")));
        let ps = Profiles::load(Some(&dir), def.clone());
        assert_eq!(ps.list().len(), 1);
        assert_eq!(ps.list()[0].id, DEFAULT_ID);

        let g = ps.create("Grandma").unwrap();
        assert!(valid_id(&g.id));
        ps.watch_for(None)
            .progress("item1", 60_000, 300_000, false, 0.0);
        ps.watch_for(Some(&g.id))
            .progress("item1", 120_000, 300_000, false, 0.0);
        ps.watch_for(None).flush();
        ps.watch_for(Some(&g.id)).flush();

        // Reload from disk: separate watch files stay isolated.
        let def2 = Arc::new(Watch::load(&dir.join("watch.json")));
        let ps2 = Profiles::load(Some(&dir), def2);
        assert_eq!(ps2.list().len(), 2);
        assert_eq!(ps2.watch_for(None).get("item1").unwrap().pos, 60_000);
        assert_eq!(
            ps2.watch_for(Some(&g.id)).get("item1").unwrap().pos,
            120_000
        );

        ps2.rename("default", "Main").unwrap();
        assert_eq!(ps2.list()[0].name, "Main");
        assert!(ps2.delete("default").is_err());
        ps2.delete(&g.id).unwrap();
        assert_eq!(ps2.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
