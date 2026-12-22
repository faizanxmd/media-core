//! Plays that outlive a restart: a snapshot of each playing and each connection, kept for a
//! week at most, and the two put together again.

use super::book::Book;
use super::plays::{is_running, item, LIVE_FOR, MAX_ATTEMPTS, MAX_SENDINGS};
use super::quality::quality;
use rusqlite::params;
use shared::json::{self, Value};
use std::collections::{HashMap, HashSet};

pub const TABLES: &str = "
CREATE TABLE IF NOT EXISTS diagnostics(
  id TEXT PRIMARY KEY, saved INTEGER NOT NULL, owner TEXT, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS diagnostics_saved ON diagnostics(saved);
";

pub struct Snapshot {
    /// `a:…` for a playing, `e:…` for a connection.
    id: String,
    saved: i64,
    /// For a connection: the playing it was for.
    play: Option<String>,
    data: Value,
}

impl Snapshot {
    pub fn new(id: String, play: Option<String>, data: Value) -> Snapshot {
        Snapshot {
            id,
            saved: crate::unix_now(),
            play,
            data,
        }
    }

    /// Writes it down, without the device, a file's name, a link, or what language was picked.
    pub fn keep(self, book: &Book) {
        let mut data = self.data;
        data.remove("device");
        let of = item(data.s("path")).to_string();
        data.remove("path");
        if crate::app::is_item_id(of.strip_prefix("cloud_").unwrap_or(&of)) {
            data.push("path", of);
        }
        data.push("engine_build", super::health::engine_build());
        hide(&mut data);
        let text = data.to_json();
        book.write(move |db| {
            db.execute(
                "INSERT INTO diagnostics(id, saved, owner, data) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE
                 SET saved = excluded.saved, owner = excluded.owner, data = excluded.data",
                params![self.id, self.saved, self.play, text],
            )
        });
    }

    /// Reads as what it is now: something that was going on when the server stopped.
    fn age(&mut self) {
        let o = &mut self.data;
        o.push("archived", true);
        o.push("saved_at", self.saved);
        let since = (crate::unix_now() - self.saved).max(0) as f64;
        for k in ["began_s_ago", "heard_s_ago", "opened_s_ago"] {
            if let Some(n) = o.get(k).and_then(Value::num) {
                o.set(k, n + since);
            }
        }
        if o.get("open").and_then(Value::bool) == Some(true) {
            o.set("open", false);
            o.set("end", "unfinished");
        }
        if let Some(mut c) = o.get("client").filter(|c| is_running(c)).cloned() {
            c.set("outcome", "unfinished");
            c.set("playing", false);
            o.set("client", c);
        }
    }
}

/// Takes language choices out, and blanks whatever looks like a link or a path.
fn hide(v: &mut Value) {
    match v {
        Value::Str(s) if looks_like_link_or_path(s) => *s = "[redacted]".into(),
        Value::Arr(a) => {
            let is_choice = |v: &Value| v.str().is_some_and(|s| s.starts_with("choice_"));
            a.retain(|event| !event.arr().get(1).is_some_and(is_choice));
            a.iter_mut().for_each(hide);
        }
        Value::Obj(o) => o.iter_mut().for_each(|(_, v)| hide(v)),
        _ => {}
    }
}

/// A link, a question mark, a `\`, or a `/` that isn't between two numbers: `cov=6117/48904`
/// says how much of a film is stored.
fn looks_like_link_or_path(s: &str) -> bool {
    let b = s.as_bytes();
    let is_digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let of_a_path = |i: usize| b[i] == b'/' && !(i > 0 && is_digit(i - 1) && is_digit(i + 1));
    s.contains("://") || s.contains(['\\', '?']) || (0..b.len()).any(of_a_path)
}

/// What the book has, newest first.
pub fn kept(book: &Book) -> Vec<Snapshot> {
    let since = book.settings().plays_since();
    let some = |ids: &str, most: usize| {
        let sql = "SELECT id, saved, owner, data FROM diagnostics WHERE saved >= ?1
                   AND id GLOB ?2 ORDER BY saved DESC, rowid DESC LIMIT ?3";
        book.find(sql, params![since, ids, most], |r| {
            Ok(Snapshot {
                id: r.get(0)?,
                saved: r.get(1)?,
                play: r.get(2)?,
                data: json::parse(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
            })
        })
    };
    let mut all = some("a:*", MAX_ATTEMPTS);
    all.extend(some("e:*", MAX_SENDINGS));
    all.retain(|s| s.data != Value::Null);
    all
}

/// Every playing with its connections, live and recent; then the connections of none. What is
/// in memory goes before what was kept.
pub fn tell(mut plays: Vec<Snapshot>, mut sendings: Vec<Snapshot>, kept: Vec<Snapshot>) -> Value {
    let both = plays.iter().chain(&sendings);
    let here: HashSet<String> = both.map(|s| s.id.clone()).collect();
    for mut s in kept.into_iter().filter(|s| !here.contains(&s.id)) {
        s.age();
        match s.id.starts_with("a:") {
            true => plays.push(s),
            false => sendings.push(s),
        }
    }
    let known: HashSet<&str> = plays.iter().map(|p| p.id.as_str()).collect();
    let mut sent_for: HashMap<String, Vec<Value>> = HashMap::new();
    let mut alone = Vec::new();
    for s in sendings {
        match s.play.filter(|p| known.contains(p.as_str())) {
            Some(play) => sent_for.entry(play).or_default().push(s.data),
            None => alone.push(s.data),
        }
    }
    let (mut live, mut recent) = (Vec::new(), Vec::new());
    for p in plays {
        let mut o = p.data;
        // First the one it began with.
        let mut sent = sent_for.remove(&p.id).unwrap_or_default();
        sent.reverse();
        let report = o.get("client").cloned().unwrap_or(Value::obj());
        o.push("qoe", quality(&report, &sent));
        o.push("engine", sent);
        match is_running(&report) && o.n("heard_s_ago") < LIVE_FOR.as_secs_f64() {
            true => live.push(o),
            false => recent.push(o),
        }
    }
    let mut v = Value::obj();
    v.push("live", live);
    v.push("recent", recent);
    v.push("engine_only", alone);
    v
}

#[cfg(test)]
mod tests {
    use super::looks_like_link_or_path as hide;

    #[test]
    fn keeps_how_much_is_stored_and_hides_links_and_paths() {
        assert!(!hide("to_ms=65649 cache=hit cov=611717760/48904671872"));
        assert!(!hide("read failed: Broken pipe (os error 32)"));
        assert!(hide("https://cdn.example/f.mkv"));
        assert!(hide("/srv/data/media/Movies/X (2001)/X.mkv"));
        assert!(hide("Movies/X.mkv"));
        assert!(hide("C:\\films\\x.mkv"));
        assert!(hide("token?k=1"));
        assert!(hide("cov=1/2 at /srv/x"));
    }
}
