//! The house's Journal: what happened here, for finding out why.
//!
//! - [`problems`]: what went wrong lately, in plain words.
//! - [`plays`]: each playing, as the app told it and as the server sent it ([`sending`]).
//! - [`quality`]: how a playing felt: waits, stalls, seeks.
//! - [`telling`]: the plays as text, for `core-engine diag`.
//! - [`health`]: weeks of playings, version by version.
//! - [`habits`]: how films are watched, only for profiles that ask for it.
//! - [`keeping`]: plays that outlive a restart.
//! - [`book`]: the one place that writes to disk.
//!
//! Why each piece of a film was fetched is in the film's own Journal, in `streaming`; its
//! lines come in here with the connection that sends the film.
//!
//! Everything stays in the state folder; nothing is sent anywhere.

pub mod book;
pub mod habits;
pub mod health;
mod keeping;
pub mod plays;
pub mod problems;
mod quality;
pub mod sending;
pub mod telling;

use book::Book;
use habits::Habits;
use plays::Plays;
use problems::Problems;
use shared::json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

pub struct Journal {
    pub problems: Arc<Problems>,
    pub plays: Arc<Plays>,
    pub book: Arc<Book>,
    pub habits: Habits,
}

impl Journal {
    /// Without a state folder nothing outlives the server.
    pub fn open(state: Option<&Path>) -> Journal {
        let book = state.map(|s| Book::open(&s.join("v2"))).unwrap_or_default();
        let book = Arc::new(book);
        let problems = Problems::kept_in(book.clone());
        if let Some(s) = state {
            problems.take_in(&s.join("events.json"));
        }
        Journal {
            problems: Arc::new(problems),
            plays: Arc::new(Plays::kept_in(book.clone())),
            habits: Habits::new(book.clone()),
            book,
        }
    }

    /// An app told how a playing goes.
    pub fn heard(
        &self,
        device: Option<String>,
        profile: Option<&str>,
        body: &Value,
    ) -> Result<(), String> {
        let heard = self.plays.heard(device, body)?;
        if let Some(played) = heard.ended {
            self.book.played(played);
        }
        self.write_lost(Instant::now());
        for c in profile.iter().flat_map(|_| &heard.choices) {
            let profile = profile.unwrap_or_default();
            self.habits
                .choice(profile, &heard.title, &c.kind, &c.what, c.picked);
        }
        Ok(())
    }

    /// Writes down the playings that went quiet without saying how they ended; true if any.
    pub fn write_lost(&self, now: Instant) -> bool {
        let lost = self.plays.lost(now);
        let any = !lost.is_empty();
        lost.into_iter().for_each(|p| self.book.played(p));
        any
    }

    /// Forgets the plays, one profile's or everyone's habits, or both. Err: they may still be
    /// on disk.
    pub fn forget(&self, plays: bool, habits: bool, profile: Option<&str>) -> Result<(), String> {
        if habits {
            self.habits.forget(profile);
        }
        self.book.delete(plays, habits, profile)?;
        if plays {
            self.plays.clear_recent();
        }
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Days since 1970: what is kept for weeks is dated by day only.
fn today() -> i64 {
    crate::unix_now() / 86_400
}

/// Adds `k` when there is something to say. A figure nobody measured is left out, never 0.
fn add(o: &mut Value, k: &str, v: Option<impl Into<Value>>) {
    if let Some(v) = v {
        o.push(k, v);
    }
}

/// What happened in a report or a connection: `[ms, kind, detail]` each.
fn events(of: &Value) -> impl Iterator<Item = (i64, &str, &str)> {
    let list = of.get("events").map(Value::arr).unwrap_or_default();
    list.iter().filter_map(|e| {
        let e = e.arr();
        let detail = e.get(2).and_then(Value::str).unwrap_or("");
        Some((e.first()?.num()?.max(0.0) as i64, e.get(1)?.str()?, detail))
    })
}

/// The value `p` percent of the way up a sorted list that isn't empty.
fn percentile(sorted: &[i64], p: usize) -> i64 {
    sorted[((sorted.len() - 1) * p + 50) / 100]
}

/// `part` of `whole`, to four places.
fn share(part: i64, whole: i64) -> f64 {
    (part as f64 / whole as f64 * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
fn test_folder() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("journal-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
