//! The one place that writes the Journal to disk: `<state>/v2/journal.db`, and what to keep
//! and for how long in `journal.json`.
//!
//! Lines go through a queue of a fixed length to one thread. When it is full the line is
//! dropped and counted, so a slow disk never holds up a film. Lines the database refused are
//! counted too. Old lines go by themselves; deleting waits for the database and says whether
//! it worked.

use super::{habits, health, keeping, lock, problems, today};
use rusqlite::{Connection, OpenFlags, Params, Row};
use shared::json::{self, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Lines waiting to be written before new ones are dropped.
const QUEUE: usize = 1024;
/// How often old lines are thrown out.
const TIDY_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How long a deletion waits for room in the queue, and then for the database.
const ROOM_WAIT: Duration = Duration::from_secs(5);
const DELETE_WAIT: Duration = Duration::from_secs(30);

/// What to keep, and for how many days.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub diagnostics: bool,
    pub viewing_profiles: Vec<String>,
    pub keep_diagnostics_days: u32,
    pub keep_viewing_days: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            diagnostics: true,
            viewing_profiles: Vec::new(),
            keep_diagnostics_days: 90,
            keep_viewing_days: 365,
        }
    }
}

impl Settings {
    pub fn to_json(&self) -> Value {
        let profiles = self.viewing_profiles.iter().map(|p| p.as_str().into());
        let mut v = Value::obj();
        v.push("diagnostics", self.diagnostics);
        v.push("viewing_profiles", Value::Arr(profiles.collect()));
        v.push("keep_diagnostics_days", self.keep_diagnostics_days as i64);
        v.push("keep_viewing_days", self.keep_viewing_days as i64);
        v
    }

    fn load(path: &Path) -> Option<Settings> {
        let v = json::parse(&std::fs::read_to_string(path).ok()?).ok()?;
        let mut s = Settings::default();
        let profiles = v.get("viewing_profiles").map_or(&[][..], Value::arr);
        s.viewing_profiles = profiles
            .iter()
            .filter_map(|p| Some(p.str()?.to_string()))
            .collect();
        // One odd number doesn't cost the rest.
        let _ = s.change(&v);
        Some(s)
    }

    fn change(&mut self, b: &Value) -> Result<(), String> {
        if let Some(on) = b.get("diagnostics").and_then(Value::bool) {
            self.diagnostics = on;
        }
        if let Some(on) = b.get("viewing").and_then(Value::bool) {
            let p = b.s("profile");
            if p.is_empty() {
                return Err("profile is needed with viewing".into());
            }
            self.viewing_profiles.retain(|x| x != p);
            if on {
                self.viewing_profiles.push(p.to_string());
            }
        }
        for (k, days) in [
            ("keep_diagnostics_days", &mut self.keep_diagnostics_days),
            ("keep_viewing_days", &mut self.keep_viewing_days),
        ] {
            if let Some(n) = b.get(k).and_then(Value::num) {
                if !(1.0..=3650.0).contains(&n) {
                    return Err(format!("{k} must be 1-3650"));
                }
                *days = n as u32;
            }
        }
        Ok(())
    }

    /// Whole plays are kept for a week at most: from this second on.
    pub fn plays_since(&self) -> i64 {
        crate::unix_now() - 86_400 * i64::from(self.keep_diagnostics_days.min(7))
    }
}

type Line = Box<dyn FnOnce(&Connection) -> rusqlite::Result<usize> + Send>;

enum Job {
    Write(Line),
    Delete(Delete, SyncSender<Result<(), String>>),
    Tidy(Settings),
    /// Says when everything before it is written.
    Reached(SyncSender<()>),
}

struct Delete {
    plays: bool,
    habits: bool,
    profile: Option<String>,
}

/// Lines the database refused, and why the last time.
#[derive(Default)]
struct Refused {
    lines: AtomicU64,
    why: Mutex<String>,
}

impl Refused {
    fn note(&self, lines: u64, e: &rusqlite::Error) {
        self.lines.fetch_add(lines, Ordering::Relaxed);
        *lock(&self.why) = e.to_string();
        eprintln!("core-engine: journal write: {e}");
    }
}

/// The default one keeps nothing.
#[derive(Default)]
pub struct Book {
    folder: Option<PathBuf>,
    settings: Mutex<Settings>,
    /// None: no state folder, or a database that can't be opened.
    writer: Option<SyncSender<Job>>,
    dropped: AtomicU64,
    refused: Arc<Refused>,
}

impl Book {
    pub fn open(folder: &Path) -> Book {
        let mut book = Book {
            folder: Some(folder.to_path_buf()),
            ..Book::default()
        };
        take_over(folder);
        let settings = Settings::load(&folder.join("journal.json")).unwrap_or_default();
        book.settings = Mutex::new(settings.clone());
        let opened = std::fs::create_dir_all(folder)
            .map_err(|e| e.to_string())
            .and_then(|()| prepare(&folder.join("journal.db")).map_err(|e| e.to_string()));
        let db = match opened {
            Ok(db) => db,
            Err(e) => {
                eprintln!("core-engine: journal off: {e}");
                return book;
            }
        };
        let (tx, rx) = sync_channel(QUEUE);
        let refused = book.refused.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-journal".into())
            .spawn(move || writer(&db, &rx, settings, &refused));
        book.writer = spawned.ok().map(|_| tx);
        book
    }

    pub fn is_open(&self) -> bool {
        self.writer.is_some()
    }

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    pub fn keeps_plays(&self) -> bool {
        self.is_open() && lock(&self.settings).diagnostics
    }

    pub fn keeps_habits_of(&self, profile: &str) -> bool {
        let settings = lock(&self.settings);
        self.is_open() && settings.viewing_profiles.iter().any(|p| p == profile)
    }

    /// Lines dropped because the disk was slow, lines the database refused, and why.
    pub fn missing(&self) -> (i64, i64, String) {
        let count = |n: &AtomicU64| n.load(Ordering::Relaxed) as i64;
        let why = lock(&self.refused.why).clone();
        (count(&self.dropped), count(&self.refused.lines), why)
    }

    /// Writes a line soon, or drops it when too many wait already.
    pub fn write(
        &self,
        line: impl FnOnce(&Connection) -> rusqlite::Result<usize> + Send + 'static,
    ) {
        if let Some(tx) = &self.writer {
            if tx.try_send(Job::Write(Box::new(line))).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Queues what must not be dropped, waiting a little for room: for the manager, never
    /// for a film.
    fn insist(&self, mut job: Job) -> Result<(), String> {
        let Some(tx) = &self.writer else {
            return Ok(());
        };
        let until = Instant::now() + ROOM_WAIT;
        loop {
            job = match tx.try_send(job) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    return Err("the journal's writer has stopped".into())
                }
                Err(TrySendError::Full(_)) if Instant::now() >= until => {
                    return Err("too much waits to be written in the journal".into())
                }
                Err(TrySendError::Full(job)) => job,
            };
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits a little until what was queued is written.
    pub fn catch_up(&self) {
        let (done, wait) = sync_channel(1);
        if self.is_open() && self.insist(Job::Reached(done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }
    }

    /// Changes what is kept, as the manager asked.
    pub fn change(&self, asked: &Value) -> Result<(), String> {
        let mut settings = self.settings();
        settings.change(asked)?;
        if let Some(folder) = &self.folder {
            let text = settings.to_json().to_json();
            crate::disk::save_whole(&folder.join("journal.json"), text.as_bytes())
                .map_err(|e| format!("couldn't save what the journal keeps: {e}"))?;
        }
        *lock(&self.settings) = settings.clone();
        if let Err(e) = self.insist(Job::Tidy(settings)) {
            eprintln!("core-engine: journal settings: {e}");
        }
        Ok(())
    }

    /// Deletes what is kept, lines still queued included. Err: the database didn't say it did.
    pub fn delete(&self, plays: bool, habits: bool, profile: Option<&str>) -> Result<(), String> {
        if !self.is_open() {
            // A database that can't be opened may well hold lines from before.
            return match self.folder {
                Some(_) => Err("the journal can't be opened".into()),
                None => Ok(()),
            };
        }
        let what = Delete {
            plays,
            habits,
            profile: profile.map(str::to_string),
        };
        let (done, wait) = sync_channel(1);
        self.insist(Job::Delete(what, done))?;
        wait.recv_timeout(DELETE_WAIT)
            .unwrap_or_else(|_| Err("the database didn't answer".into()))
            .map_err(|e| format!("couldn't delete from the journal: {e}"))
    }

    /// What `sql` finds, each row through `read`; nothing when there is no reading it.
    pub fn find<T>(
        &self,
        sql: &str,
        with: impl Params,
        read: impl FnMut(&Row) -> rusqlite::Result<T>,
    ) -> Vec<T> {
        let (Some(folder), true) = (&self.folder, self.is_open()) else {
            return Vec::new();
        };
        let look = || {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
            let db = Connection::open_with_flags(folder.join("journal.db"), flags)?;
            db.busy_timeout(Duration::from_secs(2))?;
            let mut asked = db.prepare(sql)?;
            let found = asked.query_map(with, read)?;
            found.collect::<rusqlite::Result<Vec<T>>>()
        };
        look().unwrap_or_else(|e| {
            eprintln!("core-engine: journal read: {e}");
            Vec::new()
        })
    }
}

/// An older server called the Journal's files `telemetry`: gives them their new name, once.
/// The database goes last, so that a server stopped halfway carries on here the next time.
fn take_over(folder: &Path) {
    if folder.join("journal.db").exists() {
        return;
    }
    for end in ["json", "db-wal", "db-shm", "db"] {
        let old = folder.join(format!("telemetry.{end}"));
        if !old.exists() {
            continue;
        }
        if let Err(e) = std::fs::rename(&old, folder.join(format!("journal.{end}"))) {
            eprintln!("core-engine: {}: {e}", old.display());
            return;
        }
    }
}

fn prepare(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(problems::TABLES)?;
    db.execute_batch(keeping::TABLES)?;
    db.execute_batch(habits::TABLES)?;
    health::make_table(&db)?;
    // The score of a rule that was tried and never used.
    db.execute_batch("DROP TABLE IF EXISTS shadow_prefetch")?;
    let _: String = db.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    Ok(db)
}

fn writer(db: &Connection, jobs: &Receiver<Job>, mut settings: Settings, refused: &Refused) {
    let mut tidied: Option<Instant> = None;
    loop {
        if tidied.is_none_or(|t| t.elapsed() >= TIDY_EVERY) {
            tidy(db, &settings);
            tidied = Some(Instant::now());
        }
        let mut next = match jobs.recv_timeout(Duration::from_secs(60)) {
            Ok(job) => Some(job),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Lines that wait together are saved together.
        let mut lines: Vec<Line> = Vec::new();
        while let Some(Job::Write(line)) = next {
            lines.push(line);
            next = (lines.len() < 256).then(|| jobs.try_recv().ok()).flatten();
        }
        save(db, lines, refused);
        match next {
            Some(Job::Delete(what, done)) => {
                let deleted = delete(db, &what);
                if let Err(e) = &deleted {
                    refused.note(0, e);
                }
                let _ = done.try_send(deleted.map_err(|e| e.to_string()));
            }
            Some(Job::Tidy(new)) => {
                settings = new;
                tidy(db, &settings);
            }
            Some(Job::Reached(done)) => {
                let _ = done.try_send(());
            }
            Some(Job::Write(_)) | None => {}
        }
    }
}

/// Saves the lines as one: the disk is asked once for all of them.
fn save(db: &Connection, lines: Vec<Line>, refused: &Refused) {
    if lines.is_empty() {
        return;
    }
    let together = db.execute_batch("BEGIN").is_ok();
    let mut written = 0;
    for line in lines {
        match line(db) {
            Ok(_) => written += 1,
            Err(e) => refused.note(1, &e),
        }
    }
    if together {
        if let Err(e) = db.execute_batch("COMMIT") {
            let _ = db.execute_batch("ROLLBACK");
            refused.note(written, &e);
        }
    }
}

fn delete(db: &Connection, what: &Delete) -> rusqlite::Result<()> {
    let tx = db.unchecked_transaction()?;
    if what.plays {
        tx.execute_batch("DELETE FROM diagnostics; DELETE FROM attempts;")?;
    }
    for t in habits::NAMES.iter().filter(|_| what.habits) {
        match &what.profile {
            Some(p) => tx.execute(&format!("DELETE FROM {t} WHERE profile = ?1"), [p])?,
            None => tx.execute(&format!("DELETE FROM {t}"), [])?,
        };
    }
    tx.commit()
}

/// Throws out what is older than it should be.
fn tidy(db: &Connection, s: &Settings) {
    let old = |table: &str, column: &str, before: i64| {
        let sql = format!("DELETE FROM {table} WHERE {column} < ?1");
        let _ = db.execute(&sql, [before]);
    };
    old("diagnostics", "saved", s.plays_since());
    old(
        "attempts",
        "day",
        today() - i64::from(s.keep_diagnostics_days),
    );
    for t in habits::NAMES {
        old(t, "day", today() - i64::from(s.keep_viewing_days));
    }
}

#[cfg(test)]
mod tests {
    use super::super::health::Played;
    use super::super::test_folder;
    use super::*;

    #[test]
    fn a_deletion_waits_for_a_full_queue_and_for_the_database() {
        let (tx, rx) = sync_channel(1);
        let book = Book {
            folder: Some(test_folder()),
            writer: Some(tx),
            ..Book::default()
        };
        book.write(|_| Ok(0));
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            assert!(matches!(rx.recv(), Ok(Job::Write(_))));
            let Ok(Job::Delete(_, done)) = rx.recv() else {
                panic!("missing delete")
            };
            done.send(Err("refused".into())).unwrap();
        });
        let e = book.delete(true, false, None).unwrap_err();
        assert!(e.contains("refused"), "{e}");
        writer.join().unwrap();
    }

    #[test]
    fn refused_lines_are_counted_and_a_failed_deletion_says_so() {
        let dir = test_folder();
        let book = Book::open(&dir);
        Connection::open(dir.join("journal.db"))
            .unwrap()
            .execute_batch("DROP TABLE attempts; DROP TABLE prefs;")
            .unwrap();
        book.played(Played {
            outcome: "closed".into(),
            ..Played::default()
        });
        book.catch_up();
        let h = book.health();
        assert_eq!(h.n("write_failures"), 1.0, "{}", h.to_json());
        assert!(h.s("last_write_error").contains("attempts"));
        let alerts = h.get("alerts").unwrap().arr();
        assert!(alerts.iter().any(|a| a.s("message").contains("not saved")));
        let e = book.delete(false, true, Some("p1")).unwrap_err();
        assert!(e.contains("prefs"), "{e}");
        // A database that can't be opened may still hold lines; without a folder there are none.
        let shut = Book::open(&dir.join("journal.db"));
        assert!(shut.delete(true, true, None).is_err());
        assert_eq!(Book::default().delete(true, true, None), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
