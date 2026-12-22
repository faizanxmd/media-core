//! What the owner wants of a release: a few plain criteria, each Preferred or Required, as
//! defaults and for one title on top of them. A title is named by its TMDB id, so it can have
//! its own before anything of it is here. Kept in `release-prefs.json`.

use crate::choosing::cap;
use crate::disk::save_whole;
use crate::library::names::language_name;
use shared::json::{self, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// The longest written instruction kept.
pub const NOTE_MAX: usize = 240;

/// Criteria in the order they are shown, with their allowed values.
pub const CRITERIA: &[(&str, &[&str])] = &[
    ("framing", &["original", "imax", "open_matte", "ratio"]),
    ("picture", &["4k", "1080p", "disc"]),
    ("hdr", &["hdr", "dv", "hdr10", "sdr"]),
    ("language", &["english", "original", "other"]),
    ("audio", &["lossless", "atmos"]),
    ("size", &["max"]),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// One of the criterion's values, or "any" (in a title's own: whatever the defaults say).
    pub value: String,
    pub required: bool,
    /// The ratio (`ratio`), the language (`other`) or the gigabytes (`max`).
    pub param: String,
}

/// Preferences: the defaults, or what one title has of its own (missing: as the defaults).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prefs {
    pub rules: BTreeMap<String, Rule>,
    pub note: String,
    /// "stream" or "server": what adding a release does. Empty: as the defaults, or stream.
    pub storage: String,
}

impl Rule {
    /// The rule `v` gives for a criterion: None when it gives none.
    pub fn read(key: &str, v: &Value) -> Result<Option<Rule>, String> {
        let value = v.s("value").trim().to_ascii_lowercase();
        if value.is_empty() {
            return Ok(None);
        }
        let known = CRITERIA.iter().find(|(k, _)| *k == key);
        let allowed = known.is_some_and(|(_, values)| values.contains(&value.as_str()));
        if value != "any" && !allowed {
            return Err(format!("Unknown {key} choice: {value}"));
        }
        let asked = v.get("required").and_then(Value::bool) == Some(true);
        Ok(Some(Rule {
            param: read_param(key, &value, v.s("param").trim())?,
            required: asked && value != "any",
            value,
        }))
    }
}

fn read_param(key: &str, value: &str, given: &str) -> Result<String, String> {
    let number = |s: &str| s.trim().parse::<f64>().unwrap_or(0.0);
    match (key, value) {
        ("framing", "ratio") => match number(given.trim_end_matches(":1")) {
            r if (1.0..=3.0).contains(&r) => Ok(format!("{r:.2}")),
            _ => Err("Enter a ratio between 1.00 and 3.00".into()),
        },
        ("size", "max") => match number(given.trim_end_matches(char::is_alphabetic)) {
            gb if (0.1..=2000.0).contains(&gb) => Ok(((gb * 10.0).round() / 10.0).to_string()),
            _ => Err("Enter a size between 0.1 and 2000 GB".into()),
        },
        ("language", "other") => match language_name(given) {
            "" => Err("Enter a language, for example Hindi".into()),
            name => Ok(name.into()),
        },
        _ => Ok(String::new()),
    }
}

impl Prefs {
    /// Reads preferences, refusing choices that don't exist.
    pub fn from_json(v: &Value) -> Result<Prefs, String> {
        let mut p = Prefs::default();
        for (key, _) in CRITERIA {
            let rule = v.get(key).map(|r| Rule::read(key, r)).transpose()?;
            if let Some(rule) = rule.flatten() {
                p.rules.insert(key.to_string(), rule);
            }
        }
        p.note = cap(v.s("note"), NOTE_MAX);
        p.storage = v.s("storage").into();
        if !["", "stream", "server"].contains(&v.s("storage")) {
            return Err(format!("Unknown storage choice: {}", p.storage));
        }
        Ok(p)
    }

    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        for (key, _) in CRITERIA {
            if let Some(r) = self.rules.get(*key) {
                let mut rule = Value::obj();
                rule.push("value", r.value.as_str());
                rule.push("required", r.required);
                if !r.param.is_empty() {
                    rule.push("param", r.param.as_str());
                }
                o.push(key, rule);
            }
        }
        for (name, text) in [("note", &self.note), ("storage", &self.storage)] {
            if !text.is_empty() {
                o.push(name, text.as_str());
            }
        }
        o
    }

    /// These with a title's own on top.
    pub fn with(&self, own: Option<&Prefs>) -> Prefs {
        let mut out = self.clone();
        if let Some(own) = own {
            out.rules.extend(own.rules.clone());
            if !own.note.is_empty() {
                out.note = own.note.clone();
            }
            if !own.storage.is_empty() {
                out.storage = own.storage.clone();
            }
        }
        out.rules.retain(|_, r| r.value != "any");
        out
    }

    pub fn is_empty(&self) -> bool {
        *self == Prefs::default()
    }
}

/// The saved preferences.
pub struct Store {
    path: Option<PathBuf>,
    saved: Mutex<Saved>,
}

#[derive(Clone)]
struct Saved {
    defaults: Prefs,
    titles: BTreeMap<String, Prefs>,
    /// Whether the AI may read what people write, when there is one.
    ai: bool,
}

/// A title's key: `movie:<tmdb>`, `show:<tmdb>` or `title:<library id>`.
pub fn valid_key(key: &str) -> bool {
    let Some((kind, id)) = key.split_once(':') else {
        return false;
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    !id.is_empty()
        && match kind {
            "movie" | "show" => id.len() <= 12 && id.bytes().all(|b| b.is_ascii_digit()),
            "title" => id.len() <= 64 && id.bytes().all(plain),
            _ => false,
        }
}

impl Store {
    pub fn open(path: Option<PathBuf>) -> Store {
        let text = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
        let v = text.and_then(|t| json::parse(&t).ok());
        let v = v.unwrap_or(Value::Null);
        let read = |p: &Value| Prefs::from_json(p).ok();
        let titles = v.get("titles").map(Value::members).unwrap_or_default();
        let titles = titles.iter().filter(|(key, _)| valid_key(key));
        Store {
            path,
            saved: Mutex::new(Saved {
                defaults: v.get("defaults").and_then(read).unwrap_or_default(),
                titles: titles
                    .filter_map(|(key, p)| Some((key.clone(), read(p)?)))
                    .collect(),
                ai: v.get("ai").and_then(Value::bool).unwrap_or(true),
            }),
        }
    }

    fn saved(&self) -> MutexGuard<'_, Saved> {
        self.saved.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Changes what is saved, unless it can't be written down.
    fn change(&self, how: impl FnOnce(&mut Saved)) -> Result<(), String> {
        let mut saved = self.saved();
        let mut next = saved.clone();
        how(&mut next);
        if let Some(path) = &self.path {
            save_whole(path, next.to_json().to_json().as_bytes())
                .map_err(|e| format!("Couldn't save preferences: {e}"))?;
        }
        *saved = next;
        Ok(())
    }

    pub fn defaults(&self) -> Prefs {
        self.saved().defaults.clone()
    }

    /// What a title has of its own.
    pub fn title(&self, key: &str) -> Option<Prefs> {
        self.saved().titles.get(key).cloned()
    }

    /// What counts for a title: its own on top of the defaults.
    pub fn effective(&self, key: Option<&str>) -> Prefs {
        let saved = self.saved();
        saved.defaults.with(key.and_then(|k| saved.titles.get(k)))
    }

    /// The titles that have their own.
    pub fn overridden(&self) -> Vec<String> {
        self.saved().titles.keys().cloned().collect()
    }

    pub fn ai_allowed(&self) -> bool {
        self.saved().ai
    }

    pub fn set_defaults(&self, p: Prefs) -> Result<(), String> {
        self.change(|s| s.defaults = p)
    }

    /// Gives a title its own, or with `None` only the defaults again.
    pub fn set_title(&self, key: &str, own: Option<Prefs>) -> Result<(), String> {
        if !valid_key(key) {
            return Err("Unknown title".into());
        }
        self.change(|s| {
            match own.filter(|p| !p.is_empty()) {
                Some(p) => s.titles.insert(key.into(), p),
                None => s.titles.remove(key),
            };
        })
    }

    pub fn set_ai(&self, on: bool) -> Result<(), String> {
        self.change(|s| s.ai = on)
    }
}

impl Saved {
    fn to_json(&self) -> Value {
        let titles = self.titles.iter().map(|(k, p)| (k.clone(), p.to_json()));
        let mut o = Value::obj();
        o.push("v", 1);
        o.push("ai", self.ai);
        o.push("defaults", self.defaults.to_json());
        o.push("titles", Value::Obj(titles.collect()));
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(text: &str) -> Prefs {
        Prefs::from_json(&json::parse(text).unwrap()).unwrap()
    }

    #[test]
    fn overrides_inherit_and_can_say_any() {
        let d = prefs(r#"{"language":{"value":"english","required":true},"hdr":{"value":"dv"}}"#);
        let own = prefs(r#"{"hdr":{"value":"any"},"framing":{"value":"ratio","param":"1.9"}}"#);
        let both = d.with(Some(&own));
        assert!(both.rules["language"].required);
        assert!(!both.rules.contains_key("hdr"));
        assert_eq!(both.rules["framing"].param, "1.90");
        for bad in [
            r#"{"size":{"value":"max","param":"-3"}}"#,
            r#"{"hdr":{"value":"best"}}"#,
        ] {
            assert!(Prefs::from_json(&json::parse(bad).unwrap()).is_err());
        }
    }

    #[test]
    fn store_survives_a_restart_and_refuses_bad_keys() {
        let dir = std::env::temp_dir().join(format!("mc-prefs-{}", std::process::id()));
        let path = dir.join("release-prefs.json");
        let s = Store::open(Some(path.clone()));
        s.set_defaults(prefs(r#"{"picture":{"value":"4k"},"storage":"server"}"#))
            .unwrap();
        let own = prefs(r#"{"framing":{"value":"imax","required":true}}"#);
        s.set_title("movie:157336", Some(own)).unwrap();
        assert!(s.set_title("../x", None).is_err());
        s.set_ai(false).unwrap();
        let s = Store::open(Some(path));
        assert_eq!(s.defaults().storage, "server");
        assert!(s.effective(Some("movie:157336")).rules["framing"].required);
        assert!(!s.effective(Some("movie:1")).rules.contains_key("framing"));
        assert!(!s.ai_allowed());
        let _ = std::fs::remove_dir_all(dir);
    }
}
