//! When an app crashed, froze or was closed for the memory it used: what the app found out about
//! it the next time it was opened, so that the reason is here and not only on the device.

use super::book::Book;
use super::lock;
use super::plays::short;
use super::problems::Problems;
use rusqlite::params;
use shared::json::Value;
use std::sync::Mutex;

pub const TABLES: &str = "
CREATE TABLE IF NOT EXISTS crashes(
  id TEXT PRIMARY KEY, at INTEGER NOT NULL, saved INTEGER NOT NULL, platform TEXT NOT NULL,
  app_version TEXT NOT NULL, system TEXT NOT NULL, kind TEXT NOT NULL, message TEXT NOT NULL,
  detail TEXT NOT NULL);
";

/// The newest this many are kept, for as long as the Journal keeps anything.
const KEEP: i64 = 200;
/// A stack is cut off after this much: what matters stands at its top.
const LONGEST: usize = 48 << 10;

#[derive(Clone, Debug, PartialEq)]
pub struct Crash {
    /// The app's own name for it, so one sent twice is kept once.
    pub id: String,
    /// When it happened, in unix seconds.
    pub at: i64,
    pub platform: String,
    pub app_version: String,
    /// The device's model and what it runs.
    pub system: String,
    pub kind: String,
    pub message: String,
    /// The stack.
    pub detail: String,
}

impl Crash {
    fn read(b: &Value) -> Result<Crash, String> {
        let id = b.s("id").to_string();
        let plain = |c: u8| c.is_ascii_alphanumeric() || b"-_.".contains(&c);
        if !(1..=80).contains(&id.len()) || !id.bytes().all(plain) {
            return Err("id must be 1-80 letters or digits".into());
        }
        let now = crate::unix_now();
        let at = match b.n("at") as i64 {
            at if at > 0 && at <= now => at,
            _ => now,
        };
        let text = |k, max| short(b.s(k).trim(), max);
        let crash = Crash {
            id,
            at,
            platform: text("platform", 20),
            app_version: text("app_version", 40),
            system: text("system", 120),
            kind: text("kind", 20),
            message: text("message", 300),
            detail: text("detail", LONGEST),
        };
        crash.what().ok_or("no such kind of crash")?;
        Ok(crash)
    }

    fn what(&self) -> Option<&'static str> {
        Some(match self.kind.as_str() {
            "crash" | "native_crash" => "crashed",
            "freeze" => "froze and was closed",
            "memory" => "was closed because memory ran out",
            "killed" => "was closed by the system",
            _ => return None,
        })
    }

    /// In a line, for the list of problems.
    fn says(&self) -> String {
        let app = match self.platform.as_str() {
            "tv" => "TV app",
            "phone" => "phone app",
            "mac" => "Mac app",
            _ => "app",
        };
        let what = self.what().unwrap_or("crashed");
        let mut line = format!("The {app} {} {what}", self.app_version);
        if !self.message.is_empty() {
            line += &format!(": {}", self.message);
        }
        line
    }

    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("at", self.at);
        v.push("platform", self.platform.as_str());
        v.push("app_version", self.app_version.as_str());
        v.push("system", self.system.as_str());
        v.push("kind", self.kind.as_str());
        v.push("message", self.message.as_str());
        v.push("detail", self.detail.as_str());
        v
    }
}

/// Takes in crashes one at a time, so two sendings of the same one can't both be new.
#[derive(Default)]
pub struct Crashes(Mutex<()>);

impl Crashes {
    /// Err with a 4xx: it will never do. Err with a 5xx: it couldn't be kept, and may be sent
    /// again. What the owner doesn't want kept is taken and forgotten.
    pub fn take(&self, book: &Book, problems: &Problems, b: &Value) -> Result<(), (u16, String)> {
        let crash = Crash::read(b).map_err(|why| (400, why))?;
        let _one = lock(&self.0);
        if !book.keeps_plays() || has(book, &crash.id) {
            return Ok(());
        }
        let (id, says) = (crash.id.clone(), crash.says());
        book.write(move |db| {
            let c = crash;
            db.execute(
                "INSERT OR IGNORE INTO crashes
                 (id, at, saved, platform, app_version, system, kind, message, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    c.id,
                    c.at,
                    crate::unix_now(),
                    c.platform,
                    c.app_version,
                    c.system,
                    c.kind,
                    c.message,
                    c.detail
                ],
            )?;
            db.execute(
                "DELETE FROM crashes WHERE rowid NOT IN
                 (SELECT rowid FROM crashes ORDER BY rowid DESC LIMIT ?1)",
                [KEEP],
            )
        });
        // The app forgets it once this says yes.
        book.catch_up();
        if !has(book, &id) {
            return Err((503, "the crash couldn't be written down".into()));
        }
        problems.add("app", says);
        Ok(())
    }
}

fn has(book: &Book, id: &str) -> bool {
    !book
        .find("SELECT 1 FROM crashes WHERE id = ?1", [id], |_| Ok(()))
        .is_empty()
}

/// Newest first.
pub fn list(book: &Book) -> Vec<Crash> {
    let sql = "SELECT id, at, platform, app_version, system, kind, message, detail
               FROM crashes ORDER BY at DESC, rowid DESC";
    book.find(sql, [], |r| {
        Ok(Crash {
            id: r.get(0)?,
            at: r.get(1)?,
            platform: r.get(2)?,
            app_version: r.get(3)?,
            system: r.get(4)?,
            kind: r.get(5)?,
            message: r.get(6)?,
            detail: r.get(7)?,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{test_folder, Journal};
    use shared::json;

    fn crash(id: &str, kind: &str) -> Value {
        let text = format!(
            r#"{{"id":"{id}","at":1700000000,"platform":"tv","app_version":"2.1.2",
                "system":"Made-up TV, Android 12","kind":"{kind}",
                "message":"IllegalStateException: no surface","detail":"at a.b.C\nat d.e.F"}}"#
        );
        json::parse(&text).unwrap()
    }

    #[test]
    fn a_crash_is_kept_once_and_told_in_plain_words() {
        let dir = test_folder();
        let j = Journal::open(Some(&dir));
        j.crashed(&crash("c-1", "crash")).unwrap();
        j.crashed(&crash("c-1", "crash")).unwrap();
        j.crashed(&crash("c-2", "freeze")).unwrap();
        let said: Vec<String> = j.problems.list().into_iter().map(|p| p.message).collect();
        let want = [
            "The TV app 2.1.2 froze and was closed: IllegalStateException: no surface",
            "The TV app 2.1.2 crashed: IllegalStateException: no surface",
        ];
        assert_eq!(said, want);
        drop(j);
        // Also after a restart.
        let j = Journal::open(Some(&dir));
        j.crashed(&crash("c-1", "crash")).unwrap();
        let kept = list(&j.book);
        assert_eq!(kept.len(), 2);
        let first = kept.iter().find(|c| c.id == "c-1").unwrap();
        assert_eq!((first.at, first.detail.lines().count()), (1_700_000_000, 2));
        assert_eq!(first.system, "Made-up TV, Android 12");
        j.forget_plays().unwrap();
        assert!(list(&j.book).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_makes_no_sense_or_is_not_wanted_is_not_kept() {
        let dir = test_folder();
        let j = Journal::open(Some(&dir));
        for bad in [crash("", "crash"), crash("../x", "crash"), crash("c", "x")] {
            assert_eq!(j.crashed(&bad).unwrap_err().0, 400);
        }
        let mut long = crash("c-long", "crash");
        long.set("detail", "é".repeat(LONGEST + 10));
        j.crashed(&long).unwrap();
        assert_eq!(list(&j.book)[0].detail.chars().count(), LONGEST);
        let off = json::parse(r#"{"diagnostics":false}"#).unwrap();
        j.book.change(&off).unwrap();
        j.crashed(&crash("c-3", "crash")).unwrap();
        assert_eq!(list(&j.book).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
