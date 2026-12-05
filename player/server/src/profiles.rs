//! Lightweight household profiles: each profile owns its own `Watch` progress file
//! (`watch-<id>.json`), while the built-in `"default"` profile shares the existing
//! `watch.json` so every existing installation and client keeps its history untouched.

use crate::json::{self, Value};
use crate::watch::{write_atomic, Watch};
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
    default_watch: Arc<Watch>,
    readonly: bool,
    inner: Mutex<Inner>,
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
                                continue;
                            }
                            if list.iter().any(|p| p.id == id) {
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
            default_watch,
            readonly,
            inner: Mutex::new(Inner { list, watches }),
        }
    }

    pub fn list(&self) -> Vec<Profile> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .list
            .clone()
    }

    /// Resolves a profile id (from `X-Media-Core-Profile` or `?profile=`) to its `Watch`.
    /// Unknown or empty ids fall back cleanly to the default profile.
    pub fn watch_for(&self, id: Option<&str>) -> Arc<Watch> {
        let Some(id) = id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != DEFAULT_ID)
        else {
            return self.default_watch.clone();
        };
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .watches
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.default_watch.clone())
    }

    pub fn create(&self, name: &str) -> Result<Profile, String> {
        if self.readonly {
            return Err("profiles.json is damaged; refusing to overwrite".into());
        }
        let name = clean_name(name)?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.list.len() >= 12 {
            return Err("too many profiles".into());
        }
        let base = slug(&name);
        let mut id = base.clone();
        let mut n = 2usize;
        while id == DEFAULT_ID || g.list.iter().any(|p| p.id == id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        let w = match &self.state {
            Some(dir) => {
                let p = dir.join(format!("watch-{id}.json"));
                let _ = std::fs::remove_file(&p);
                Arc::new(Watch::load(&p))
            }
            None => Arc::new(Watch::memory()),
        };
        let profile = Profile {
            id: id.clone(),
            name,
            default: false,
        };
        g.watches.insert(id, w);
        g.list.push(profile.clone());
        self.save_locked(&g);
        Ok(profile)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Profile, String> {
        if self.readonly {
            return Err("profiles.json is damaged; refusing to overwrite".into());
        }
        let name = clean_name(name)?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(p) = g.list.iter_mut().find(|p| p.id == id) else {
            return Err("profile not found".into());
        };
        p.name = name;
        let out = p.clone();
        self.save_locked(&g);
        Ok(out)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        if self.readonly {
            return Err("profiles.json is damaged; refusing to overwrite".into());
        }
        if id == DEFAULT_ID {
            return Err("cannot delete the default profile".into());
        }
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let before = g.list.len();
        g.list.retain(|p| p.id != id);
        if g.list.len() == before {
            return Err("profile not found".into());
        }
        if let Some(w) = g.watches.remove(id) {
            w.invalidate();
        }
        if let Some(dir) = &self.state {
            let _ = std::fs::remove_file(dir.join(format!("watch-{id}.json")));
        }
        self.save_locked(&g);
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
    pub fn latest_watch(&self, id: &str) -> Option<crate::watch::WState> {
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

    fn save_locked(&self, g: &Inner) {
        let Some(dir) = &self.state else {
            return;
        };
        let arr = Value::Arr(g.list.iter().map(Profile::to_json).collect());
        let _ = write_atomic(&dir.join("profiles.json"), arr.to_json().as_bytes());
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

fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "profile".into()
    } else {
        out.chars().take(24).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(g.id, "grandma");
        ps.watch_for(None)
            .progress("item1", 60_000, 300_000, false, 0.0);
        ps.watch_for(Some("grandma"))
            .progress("item1", 120_000, 300_000, false, 0.0);
        ps.watch_for(None).flush();
        ps.watch_for(Some("grandma")).flush();

        // Reload from disk: separate watch files stay isolated.
        let def2 = Arc::new(Watch::load(&dir.join("watch.json")));
        let ps2 = Profiles::load(Some(&dir), def2);
        assert_eq!(ps2.list().len(), 2);
        assert_eq!(ps2.watch_for(None).get("item1").unwrap().pos, 60_000);
        assert_eq!(
            ps2.watch_for(Some("grandma")).get("item1").unwrap().pos,
            120_000
        );

        ps2.rename("default", "Main").unwrap();
        assert_eq!(ps2.list()[0].name, "Main");
        assert!(ps2.delete("default").is_err());
        ps2.delete("grandma").unwrap();
        assert_eq!(ps2.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
