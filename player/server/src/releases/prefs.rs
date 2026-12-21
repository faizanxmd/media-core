//! Release preference criteria and persistent per-title preference store.

use super::{cap, language_name, CRITERIA, NOTE_MAX};
use crate::catalog::write_atomic_private;
use crate::json::{self, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// One of the criterion's values, or "any" (in a title's override: use Any, not the default).
    pub value: String,
    pub required: bool,
    /// The ratio (`ratio`), the language (`other`) or the gigabytes (`max`).
    pub param: String,
}

/// A set of preferences: the global defaults, or one title's overrides (missing = inherit).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prefs {
    pub rules: BTreeMap<String, Rule>,
    pub note: String,
    /// "stream" or "server": what adding a release does. Empty = inherit (stream by default).
    pub storage: String,
}

pub(super) fn valid_param(key: &str, value: &str, param: &str) -> Result<String, String> {
    let p = param.trim();
    match (key, value) {
        ("framing", "ratio") => match p.trim_end_matches(":1").trim().parse::<f64>() {
            Ok(r) if (1.0..=3.0).contains(&r) => Ok(format!("{:.2}", r)),
            _ => Err("Enter a ratio between 1.00 and 3.00".into()),
        },
        ("size", "max") => match p
            .trim_end_matches(|c: char| c.is_ascii_alphabetic())
            .trim()
            .parse::<f64>()
        {
            Ok(g) if (0.1..=2000.0).contains(&g) => Ok(format!("{}", (g * 10.0).round() / 10.0)),
            _ => Err("Enter a size between 0.1 and 2000 GB".into()),
        },
        ("language", "other") => {
            let name = language_name(p);
            if name.is_empty() {
                Err("Enter a language, for example Hindi".into())
            } else {
                Ok(name)
            }
        }
        _ => Ok(String::new()),
    }
}

impl Prefs {
    /// Reads preferences from JSON, refusing unknown criteria, values or bad parameters.
    pub fn from_json(v: &Value) -> Result<Prefs, String> {
        let mut p = Prefs::default();
        for (key, values) in CRITERIA {
            let Some(r) = v.get(key) else { continue };
            if matches!(r, Value::Null) {
                continue;
            }
            let value = r.s("value").trim().to_ascii_lowercase();
            if value.is_empty() {
                continue;
            }
            if value != "any" && !values.contains(&value.as_str()) {
                return Err(format!("Unknown {key} choice: {value}"));
            }
            let param = valid_param(key, &value, r.s("param"))?;
            let required = value != "any" && r.get("required").and_then(Value::bool) == Some(true);
            p.rules.insert(
                key.to_string(),
                Rule {
                    value,
                    required,
                    param,
                },
            );
        }
        p.note = cap(v.s("note"), NOTE_MAX);
        p.storage = match v.s("storage") {
            "stream" | "server" => v.s("storage").to_string(),
            "" => String::new(),
            other => return Err(format!("Unknown storage choice: {other}")),
        };
        Ok(p)
    }

    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        for (key, _) in CRITERIA {
            if let Some(r) = self.rules.get(*key) {
                let mut x = Value::obj();
                x.push("value", r.value.as_str());
                x.push("required", r.required);
                if !r.param.is_empty() {
                    x.push("param", r.param.as_str());
                }
                o.push(key, x);
            }
        }
        if !self.note.is_empty() {
            o.push("note", self.note.as_str());
        }
        if !self.storage.is_empty() {
            o.push("storage", self.storage.as_str());
        }
        o
    }

    /// These defaults with a title's overrides on top.
    pub fn with(&self, over: Option<&Prefs>) -> Prefs {
        let mut out = self.clone();
        if let Some(o) = over {
            for (k, r) in &o.rules {
                out.rules.insert(k.clone(), r.clone());
            }
            if !o.note.is_empty() {
                out.note = o.note.clone();
            }
            if !o.storage.is_empty() {
                out.storage = o.storage.clone();
            }
        }
        out.rules.retain(|_, r| r.value != "any");
        out
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.note.is_empty() && self.storage.is_empty()
    }
}

/// The saved defaults and per-title preferences (`<state>/v2/release-prefs.json`).
pub struct Store {
    path: Option<PathBuf>,
    inner: Mutex<Saved>,
}

#[derive(Clone, Debug, Default)]
struct Saved {
    defaults: Prefs,
    titles: BTreeMap<String, Prefs>,
    /// Whether written instructions may be sent to the AI (when one is set up).
    ai: bool,
}

/// A title's key: `movie:<tmdb>`, `show:<tmdb>` or `title:<library id>`.
pub fn valid_key(k: &str) -> bool {
    let (kind, id) = match k.split_once(':') {
        Some(x) => x,
        None => return false,
    };
    match kind {
        "movie" | "show" => {
            !id.is_empty() && id.len() <= 12 && id.bytes().all(|b| b.is_ascii_digit())
        }
        "title" => {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
        _ => false,
    }
}

impl Store {
    pub fn open(path: Option<PathBuf>) -> Store {
        let mut saved = Saved {
            ai: true,
            ..Saved::default()
        };
        if let Some(v) = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| json::parse(&s).ok())
        {
            if let Some(d) = v.get("defaults").and_then(|d| Prefs::from_json(d).ok()) {
                saved.defaults = d;
            }
            for (k, p) in v.get("titles").map(Value::members).unwrap_or_default() {
                if let (true, Ok(p)) = (valid_key(k), Prefs::from_json(p)) {
                    saved.titles.insert(k.clone(), p);
                }
            }
            if let Some(ai) = v.get("ai").and_then(Value::bool) {
                saved.ai = ai;
            }
        }
        Store {
            path,
            inner: Mutex::new(saved),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Saved> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn save(&self, s: &Saved) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut v = Value::obj();
        v.push("v", 1i64);
        v.push("ai", s.ai);
        v.push("defaults", s.defaults.to_json());
        let mut t = Value::obj();
        for (k, p) in &s.titles {
            t.push(k, p.to_json());
        }
        v.push("titles", t);
        write_atomic_private(path, v.to_json().as_bytes())
            .map_err(|e| format!("Couldn't save preferences: {e}"))
    }

    pub fn defaults(&self) -> Prefs {
        self.lock().defaults.clone()
    }

    pub fn title(&self, key: &str) -> Option<Prefs> {
        self.lock().titles.get(key).cloned()
    }

    pub fn effective(&self, key: Option<&str>) -> Prefs {
        let s = self.lock();
        s.defaults.with(key.and_then(|k| s.titles.get(k)))
    }

    pub fn ai_allowed(&self) -> bool {
        self.lock().ai
    }

    pub fn set_defaults(&self, p: Prefs) -> Result<(), String> {
        let mut s = self.lock();
        let mut next = s.clone();
        next.defaults = p;
        self.save(&next)?;
        *s = next;
        Ok(())
    }

    /// Sets (or with `None`, removes) a title's overrides.
    pub fn set_title(&self, key: &str, p: Option<Prefs>) -> Result<(), String> {
        if !valid_key(key) {
            return Err("Unknown title".into());
        }
        let mut s = self.lock();
        let mut next = s.clone();
        match p.filter(|p| !p.is_empty()) {
            Some(p) => next.titles.insert(key.to_string(), p),
            None => next.titles.remove(key),
        };
        self.save(&next)?;
        *s = next;
        Ok(())
    }

    pub fn set_ai(&self, on: bool) -> Result<(), String> {
        let mut s = self.lock();
        let mut next = s.clone();
        next.ai = on;
        self.save(&next)?;
        *s = next;
        Ok(())
    }

    pub fn overridden(&self) -> Vec<String> {
        self.lock().titles.keys().cloned().collect()
    }
}
