//! What went wrong lately, in plain words, for the web page: a download that failed, a film that
//! wouldn't open, TMDB out of reach. The newest `KEEP` are kept in `<state>/events.json`.

use crate::disk::save_whole;
use crate::journal::lock;
use crate::json::{self, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const KEEP: usize = 100;

/// One problem: when, what part of the server (`download`, `stream`, `library`, `tmdb`), and
/// what happened.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub at: i64,
    pub kind: String,
    pub message: String,
}

impl Problem {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("at", self.at);
        v.push("kind", self.kind.as_str());
        v.push("message", self.message.as_str());
        v
    }
}

pub struct Problems {
    path: Option<PathBuf>,
    list: Mutex<VecDeque<Problem>>,
}

impl Problems {
    pub fn load(state: Option<&Path>) -> Problems {
        let path = state.map(|s| s.join("events.json"));
        let list = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| json::parse(&s).ok())
            .map(|v| {
                v.get("events")
                    .map(Value::arr)
                    .unwrap_or_default()
                    .iter()
                    .map(|e| Problem {
                        at: e.n("at") as i64,
                        kind: e.s("kind").to_string(),
                        message: e.s("message").to_string(),
                    })
                    .filter(|e| !e.message.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Problems {
            path,
            list: Mutex::new(list),
        }
    }

    /// Notes a problem. The same message again within a minute only moves it to the top.
    pub fn add(&self, kind: &str, message: impl Into<String>) {
        let message = message.into();
        let at = crate::unix_now();
        let mut l = lock(&self.list);
        if let Some(i) = l
            .iter()
            .position(|e| e.kind == kind && e.message == message && at - e.at < 60)
        {
            l.remove(i);
        }
        l.push_front(Problem {
            at,
            kind: kind.to_string(),
            message,
        });
        l.truncate(KEEP);
        if let Some(p) = &self.path {
            let mut root = Value::obj();
            root.push(
                "events",
                Value::Arr(l.iter().map(Problem::to_json).collect()),
            );
            let _ = save_whole(p, root.to_json().as_bytes());
        }
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Problem> {
        lock(&self.list).iter().cloned().collect()
    }

    pub fn clear(&self) {
        lock(&self.list).clear();
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_newest_first_folds_repeats_and_survives_a_restart() {
        let dir = crate::journal::test_folder();
        let ev = Problems::load(Some(&dir));
        ev.add("download", "Dune: link expired");
        ev.add("stream", "Arrival: file is missing");
        ev.add("download", "Dune: link expired");
        let l = ev.list();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].message, "Dune: link expired");
        let again = Problems::load(Some(&dir));
        assert_eq!(again.list().len(), 2);
        assert_eq!(again.list()[0].message, "Dune: link expired");
        again.clear();
        assert!(Problems::load(Some(&dir)).list().is_empty());
        // Cap enforcement (in-memory to avoid 150 redundant fsyncs).
        let mem = Problems::load(None);
        for i in 0..150 {
            mem.add("library", format!("problem {i}"));
        }
        assert_eq!(mem.list().len(), KEEP);
        assert_eq!(mem.list()[0].message, "problem 149");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
