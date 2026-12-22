//! What went wrong lately, in plain words, for the web page: a download that failed, a film that
//! wouldn't open, TMDB out of reach. The newest `KEEP` outlive a restart.

use super::book::Book;
use crate::journal::lock;
use rusqlite::params;
use shared::json::{self, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

const KEEP: usize = 100;
/// The same problem again within this many seconds only moves to the top.
const AGAIN: i64 = 60;

pub const TABLES: &str = "
CREATE TABLE IF NOT EXISTS problems(
  at INTEGER NOT NULL, kind TEXT NOT NULL, message TEXT NOT NULL);
";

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

/// The default one forgets everything with the server.
#[derive(Default)]
pub struct Problems {
    book: Arc<Book>,
    list: Mutex<VecDeque<Problem>>,
}

impl Problems {
    pub fn kept_in(book: Arc<Book>) -> Problems {
        let sql = "SELECT at, kind, message FROM problems ORDER BY rowid DESC";
        let list = book.find(sql, [], |r| {
            Ok(Problem {
                at: r.get(0)?,
                kind: r.get(1)?,
                message: r.get(2)?,
            })
        });
        Problems {
            book,
            list: Mutex::new(list.into()),
        }
    }

    pub fn add(&self, kind: &str, message: impl Into<String>) {
        self.note(Problem {
            at: crate::unix_now(),
            kind: kind.to_string(),
            message: message.into(),
        });
    }

    fn note(&self, p: Problem) {
        let mut l = lock(&self.list);
        l.retain(|e| e.kind != p.kind || e.message != p.message || p.at - e.at >= AGAIN);
        l.push_front(p.clone());
        l.truncate(KEEP);
        self.book.write(move |db| {
            db.execute(
                "DELETE FROM problems WHERE kind = ?1 AND message = ?2 AND ?3 - at < ?4",
                params![p.kind, p.message, p.at, AGAIN],
            )?;
            db.execute(
                "INSERT INTO problems(at, kind, message) VALUES (?1, ?2, ?3)",
                params![p.at, p.kind, p.message],
            )?;
            db.execute(
                "DELETE FROM problems WHERE rowid NOT IN
                 (SELECT rowid FROM problems ORDER BY rowid DESC LIMIT ?1)",
                [KEEP as i64],
            )
        });
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Problem> {
        lock(&self.list).iter().cloned().collect()
    }

    pub fn clear(&self) {
        let mut l = lock(&self.list);
        l.clear();
        self.book.write(|db| db.execute("DELETE FROM problems", []));
    }

    /// Takes in the list an older server kept in a file of its own, once.
    pub fn take_in(&self, file: &Path) {
        let Ok(text) = std::fs::read_to_string(file) else {
            return;
        };
        if !self.book.is_open() {
            return;
        }
        let old = json::parse(&text).unwrap_or(Value::Null);
        let old = old.get("events").map(Value::arr).unwrap_or_default();
        for e in old.iter().rev().filter(|e| !e.s("message").is_empty()) {
            self.note(Problem {
                at: e.n("at") as i64,
                kind: e.s("kind").to_string(),
                message: e.s("message").to_string(),
            });
        }
        self.book.catch_up();
        let _ = std::fs::remove_file(file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_newest_first_folds_repeats_and_survives_a_restart() {
        let dir = crate::journal::test_folder();
        let open = || Problems::kept_in(Arc::new(Book::open(&dir)));
        let ev = open();
        // What an older server left.
        let file = dir.join("events.json");
        let old = r#"{"events":[{"at":20,"kind":"tmdb","message":"newer"},
                                {"at":10,"kind":"tmdb","message":"older"}]}"#;
        std::fs::write(&file, old).unwrap();
        ev.take_in(&file);
        assert!(!file.exists());
        ev.add("download", "Dune: link expired");
        ev.add("stream", "Arrival: file is missing");
        ev.add("download", "Dune: link expired");
        let l = ev.list();
        let said: Vec<&str> = l.iter().map(|p| p.message.as_str()).collect();
        let want = [
            "Dune: link expired",
            "Arrival: file is missing",
            "newer",
            "older",
        ];
        assert_eq!(said, want);
        ev.book.catch_up();
        assert_eq!(open().list(), l);
        for i in 0..150 {
            ev.add("library", format!("problem {i}"));
        }
        assert_eq!(ev.list().len(), KEEP);
        assert_eq!(ev.list()[0].message, "problem 149");
        ev.book.catch_up();
        assert_eq!(open().list(), ev.list());
        ev.clear();
        ev.book.catch_up();
        assert!(open().list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
