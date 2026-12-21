//! Household profiles. SQLite owns all progress after startup migration.

use crate::json::JsonExt;
use crate::json::{self, Value};
use crate::watch::{write_atomic, Watch};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The primary profile inherits legacy progress from `watch.json`.
pub const DEFAULT_ID: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub default: bool,
}

impl Profile {
    pub fn to_json(&self) -> Value {
        json::to_value(self)
    }
}

pub struct Profiles {
    state: Option<PathBuf>,
    readonly: bool,
    inner: Mutex<Vec<Profile>>,
    library: Arc<crate::library::Library>,
}

impl Profiles {
    pub fn load(state: Option<&Path>, library: Arc<crate::library::Library>) -> Profiles {
        let mut list = vec![Profile {
            id: DEFAULT_ID.into(),
            name: "Default".into(),
            default: true,
        }];
        let mut readonly = false;

        if let Some(dir) = state {
            let path = dir.join("profiles.json");
            match std::fs::read_to_string(&path) {
                Ok(text) => match json::parse(&text) {
                    Ok(Value::Array(items)) => {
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
            inner: Mutex::new(list),
            library,
        }
    }

    pub fn list(&self) -> Vec<Profile> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn watch_for(&self, id: Option<&str>) -> Watch {
        let id = self
            .resolve_id(id)
            .unwrap_or_else(|| DEFAULT_ID.to_string());
        Watch::view(self.library.v1_watch_states(&id).unwrap_or_default())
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
            .iter()
            .any(|p| p.id == id)
            .then(|| id.to_string())
    }

    pub fn create(&self, name: &str) -> Result<Profile, (u16, String)> {
        let name = clean_name(name).map_err(|e| (400, e))?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.len() >= 12 {
            return Err((400, "too many profiles".into()));
        }
        // Names can be reused. A late upload must never follow a reused name.
        let id = format!("p-{}", crate::auth::rand_hex(16));
        let profile = Profile {
            id,
            name,
            default: false,
        };
        let mut list = g.clone();
        list.push(profile.clone());
        self.save(&list)?;
        *g = list;
        Ok(profile)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Profile, (u16, String)> {
        let name = clean_name(name).map_err(|e| (400, e))?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut list = g.clone();
        let Some(p) = list.iter_mut().find(|p| p.id == id) else {
            return Err((404, "profile not found".into()));
        };
        p.name = name;
        let out = p.clone();
        self.save(&list)?;
        *g = list;
        Ok(out)
    }

    /// Keep deletion serialized with the actual database write, including retries.
    pub(crate) fn with_viewer<T>(&self, id: &str, write: impl FnOnce() -> T) -> Option<T> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.iter().any(|p| p.id == id).then(write)
    }

    pub fn delete(&self, id: &str) -> Result<(), (u16, String)> {
        if id == DEFAULT_ID {
            return Err((400, "cannot delete the default profile".into()));
        }
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut list = g.clone();
        list.retain(|p| p.id != id);
        if list.len() == g.len() {
            return Err((404, "profile not found".into()));
        }
        if self.state.is_some() && self.library.path().is_none() {
            return Err((503, "Library storage unavailable".into()));
        }
        self.library
            .delete_profile_history(id, || self.save(&list))?;
        *g = list;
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
        let arr = Value::Array(list.iter().map(Profile::to_json).collect());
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
    fn profile_lifecycle_and_failed_save_rollback() {
        let dir = std::env::temp_dir().join(format!("mc-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let load = || {
            Profiles::load(
                Some(&dir),
                Arc::new(crate::library::Library::open(&dir).unwrap()),
            )
        };
        let ps = load();
        assert_eq!(ps.list().len(), 1);
        assert_eq!(ps.list()[0].id, DEFAULT_ID);

        let g = ps.create("Grandma").unwrap();
        assert!(valid_id(&g.id));

        // Failed atomic write leaves in-memory and on-disk profiles intact.
        let before = ps.list();
        std::fs::create_dir(dir.join("profiles.json.tmp")).unwrap();
        assert!(ps.create("Lake").is_err());
        assert!(ps.rename(&g.id, "Sky").is_err());
        assert!(ps.delete(&g.id).is_err());
        assert_eq!(ps.list(), before);
        std::fs::remove_dir(dir.join("profiles.json.tmp")).unwrap();

        let ps2 = load();
        assert_eq!(ps2.list(), before);
        ps2.rename("default", "Main").unwrap();
        assert_eq!(ps2.list()[0].name, "Main");
        assert!(ps2.delete("default").is_err());
        ps2.delete(&g.id).unwrap();
        assert_eq!(ps2.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
