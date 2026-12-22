//! Recent problems, in plain words, for the admin page: a download that failed, a film that
//! wouldn't open, TMDB out of reach. The newest `KEEP` are kept in `<state>/events.json`.

use crate::json::{self, Value};
use crate::library::catalog::write_atomic_private;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const KEEP: usize = 100;

/// One problem: when, what part of the server (`download`, `stream`, `library`, `tmdb`), and
/// what happened.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub at: i64,
    pub kind: String,
    pub message: String,
}

impl Event {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("at", self.at);
        v.push("kind", self.kind.as_str());
        v.push("message", self.message.as_str());
        v
    }
}

pub struct Events {
    path: Option<PathBuf>,
    list: Mutex<VecDeque<Event>>,
}

impl Events {
    pub fn load(state: Option<&Path>) -> Events {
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
                    .map(|e| Event {
                        at: e.n("at") as i64,
                        kind: e.s("kind").to_string(),
                        message: e.s("message").to_string(),
                    })
                    .filter(|e| !e.message.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Events {
            path,
            list: Mutex::new(list),
        }
    }

    /// Notes a problem. The same message again within a minute only moves it to the top.
    pub fn add(&self, kind: &str, message: impl Into<String>) {
        let message = message.into();
        let at = unix_now();
        let mut l = self.list.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(i) = l
            .iter()
            .position(|e| e.kind == kind && e.message == message && at - e.at < 60)
        {
            l.remove(i);
        }
        l.push_front(Event {
            at,
            kind: kind.to_string(),
            message,
        });
        l.truncate(KEEP);
        if let Some(p) = &self.path {
            let mut root = Value::obj();
            root.push("events", Value::Arr(l.iter().map(Event::to_json).collect()));
            let _ = write_atomic_private(p, root.to_json().as_bytes());
        }
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Event> {
        self.list
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        self.list.lock().unwrap_or_else(|p| p.into_inner()).clear();
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_newest_first_folds_repeats_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("core-engine-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ev = Events::load(Some(&dir));
        ev.add("download", "Dune: link expired");
        ev.add("stream", "Arrival: file is missing");
        ev.add("download", "Dune: link expired");
        let l = ev.list();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].message, "Dune: link expired");
        let again = Events::load(Some(&dir));
        assert_eq!(again.list().len(), 2);
        assert_eq!(again.list()[0].message, "Dune: link expired");
        again.clear();
        assert!(Events::load(Some(&dir)).list().is_empty());
        // Cap enforcement (in-memory to avoid 150 redundant fsyncs).
        let mem = Events::load(None);
        for i in 0..150 {
            mem.add("library", format!("problem {i}"));
        }
        assert_eq!(mem.list().len(), KEEP);
        assert_eq!(mem.list()[0].message, "problem 149");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
