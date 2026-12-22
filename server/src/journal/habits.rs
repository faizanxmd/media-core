//! How films are watched, only for profiles that ask for it: which parts were watched, where
//! the viewer paused, jumped or gave up, which sound and subtitles they chose, and what they
//! looked at first. Dated by day only. What was typed into search is never kept.
//!
//! Apps only say where they are in a film now and then. The rest is worked out from that.

use super::book::Book;
use super::{lock, today};
use rusqlite::params;
use shared::json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const TABLES: &str = "
CREATE TABLE IF NOT EXISTS intervals(day INTEGER NOT NULL, profile TEXT NOT NULL,
  title TEXT NOT NULL, start_ms INTEGER, end_ms INTEGER, dur_ms INTEGER);
CREATE TABLE IF NOT EXISTS view_events(day INTEGER NOT NULL, profile TEXT NOT NULL,
  title TEXT NOT NULL, kind TEXT, pos_ms INTEGER, to_ms INTEGER);
CREATE TABLE IF NOT EXISTS prefs(day INTEGER NOT NULL, profile TEXT NOT NULL,
  kind TEXT NOT NULL, title TEXT NOT NULL, value TEXT NOT NULL, flag INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS prefs_p ON prefs(profile, kind);
CREATE INDEX IF NOT EXISTS intervals_pt ON intervals(profile, title);
CREATE INDEX IF NOT EXISTS events_pt ON view_events(profile, title);
";
pub const NAMES: [&str; 3] = ["intervals", "view_events", "prefs"];

/// Viewers followed at once, and places remembered where somebody stopped.
const MAX_VIEWERS: usize = 64;
const MAX_STOPS: usize = 256;
/// Someone not heard from in this long has stopped watching.
const GONE_AFTER: Duration = Duration::from_secs(15 * 60);

/// Where an app says a viewer is.
#[derive(Clone, Copy)]
pub struct Report<'a> {
    pub profile: &'a str,
    /// The app's id for this playing; older apps have none.
    pub session: &'a str,
    pub title: &'a str,
    pub pos_ms: i64,
    pub dur_ms: i64,
    pub ended: bool,
}

pub struct Habits {
    book: Arc<Book>,
    following: Mutex<Following>,
}

impl Habits {
    pub fn new(book: Arc<Book>) -> Habits {
        Habits {
            book,
            following: Mutex::default(),
        }
    }

    pub fn progress(&self, at: Instant, r: &Report) {
        if !self.book.keeps_habits_of(r.profile) {
            return;
        }
        let mut seen = Vec::new();
        lock(&self.following).report(at, r, &mut seen);
        for Seen { who, what } in seen {
            self.book.write(move |db| match what {
                What::Watched { from, to, dur } => db.execute(
                    "INSERT INTO intervals VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![today(), who.0, who.1, from, to, dur],
                ),
                What::Did { kind, at, to } => db.execute(
                    "INSERT INTO view_events VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![today(), who.0, who.1, kind, at, to],
                ),
            });
        }
    }

    /// Sound (`audio`) or subtitles (`subtitle`) chosen, by the viewer or by the player.
    pub fn choice(&self, profile: &str, title: &str, kind: &str, what: &str, picked: bool) {
        if matches!(kind, "audio" | "subtitle") {
            self.note(profile, kind, title, what, picked);
        }
    }

    /// A title's page was opened.
    pub fn looked_at(&self, profile: &str, title: &str) {
        self.note(profile, "page", title, "", true);
    }

    /// Something was searched for. What, isn't asked.
    pub fn searched(&self, profile: &str, found: bool) {
        self.note(profile, "search", "", "", found);
    }

    fn note(&self, profile: &str, kind: &str, title: &str, value: &str, flag: bool) {
        if !self.book.keeps_habits_of(profile) {
            return;
        }
        let (profile, kind) = (profile.to_string(), kind.to_string());
        let title: String = title.chars().take(512).collect();
        let value: String = value.chars().take(64).collect();
        self.book.write(move |db| {
            db.execute(
                "INSERT INTO prefs VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![today(), profile, kind, title, value, flag],
            )
        });
    }

    /// Forgets where one profile, or everyone, is. What is on disk is the book's to delete.
    pub fn forget(&self, profile: Option<&str>) {
        let mut f = lock(&self.following);
        let stays = |who: &Who| profile.is_some_and(|p| who.0 != p);
        f.viewers.retain(|_, v| stays(&v.who));
        f.stops.retain(|who, _| stays(who));
    }

    /// What is known of one profile: each title, choices, and looking around; with `title`,
    /// also how often each fiftieth of it was watched.
    pub fn to_json(&self, profile: &str, title: Option<&str>) -> Value {
        let mut v = Value::obj();
        v.push("profile", profile);
        v.push("collecting", self.book.keeps_habits_of(profile));
        v.push("titles", self.titles(profile));
        v.push("choices", self.choices(profile));
        v.push("browsing", self.browsing(profile));
        if let Some(title) = title {
            v.push("heatmap", self.heatmap(profile, title));
        }
        v
    }

    fn titles(&self, profile: &str) -> Vec<Value> {
        let did: Vec<(String, String, i64)> = self.book.find(
            "SELECT title, kind, COUNT(*) FROM view_events WHERE profile = ?1 GROUP BY title, kind",
            [profile],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        );
        let mut titles: Vec<(String, i64, i64)> = self.book.find(
            "SELECT title, SUM(end_ms - start_ms), MAX(dur_ms) FROM intervals
             WHERE profile = ?1 GROUP BY title ORDER BY MAX(day) DESC LIMIT 200",
            [profile],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        );
        let mut listed: HashSet<String> = titles.iter().map(|t| t.0.clone()).collect();
        for (title, ..) in &did {
            // Jumped straight to the end, say: something happened, nothing was watched.
            if listed.insert(title.clone()) {
                titles.push((title.clone(), 0, 0));
            }
        }
        let mut counts: BTreeMap<(&str, &str), i64> = BTreeMap::new();
        for (title, kind, n) in &did {
            counts.insert((title, kind), *n);
        }
        titles
            .iter()
            .map(|(title, watched, dur)| {
                let mut o = Value::obj();
                o.push("title", title.as_str());
                o.push("watched_ms", *watched);
                o.push("duration_ms", *dur);
                for kind in DID {
                    let n = counts.get(&(title.as_str(), kind)).copied();
                    o.push(kind, n.unwrap_or(0));
                }
                o
            })
            .collect()
    }

    fn choices(&self, profile: &str) -> Vec<Value> {
        self.book.find(
            "SELECT kind, value, SUM(flag), SUM(1 - flag) FROM prefs
             WHERE profile = ?1 AND kind IN ('audio', 'subtitle')
             GROUP BY kind, value ORDER BY COUNT(*) DESC LIMIT 50",
            [profile],
            |r| {
                let mut o = Value::obj();
                o.push("kind", r.get::<_, String>(0)?);
                o.push("value", r.get::<_, String>(1)?);
                o.push("picked", r.get::<_, i64>(2)?);
                o.push("auto", r.get::<_, i64>(3)?);
                Ok(o)
            },
        )
    }

    fn browsing(&self, profile: &str) -> Value {
        let mut o = Value::obj();
        for (name, what, only) in [
            ("pages", "*", "kind = 'page'"),
            ("searches", "*", "kind = 'search'"),
            ("empty_searches", "*", "kind = 'search' AND flag = 0"),
            (
                "opened_not_played",
                "DISTINCT title",
                "kind = 'page'
                 AND title NOT IN (SELECT title FROM intervals WHERE profile = ?1)
                 AND title NOT IN (SELECT title FROM view_events WHERE profile = ?1)",
            ),
        ] {
            let sql = format!("SELECT COUNT({what}) FROM prefs WHERE profile = ?1 AND {only}");
            let n: Vec<i64> = self.book.find(&sql, [profile], |r| r.get(0));
            o.push(name, n.first().copied().unwrap_or(0));
        }
        o
    }

    fn heatmap(&self, profile: &str, title: &str) -> Vec<Value> {
        const STEPS: usize = 50;
        let watched: Vec<(i64, i64, i64)> = self.book.find(
            "SELECT start_ms, end_ms, dur_ms FROM intervals WHERE profile = ?1 AND title = ?2",
            [profile, title],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        );
        let long = watched.iter().map(|&(_, to, dur)| dur.max(to)).max();
        let Some(long) = long.filter(|&ms| ms > 0) else {
            return Vec::new();
        };
        let step = long as f64 / STEPS as f64;
        let times = |i: usize| -> f64 {
            let (start, end) = (i as f64 * step, (i + 1) as f64 * step);
            let part = |&(from, to, _): &(i64, i64, i64)| {
                ((to as f64).min(end) - (from as f64).max(start)).max(0.0) / step
            };
            watched.iter().map(part).sum()
        };
        let hundredths = |n: f64| Value::Num((n * 100.0).round() / 100.0);
        (0..STEPS).map(|i| hundredths(times(i))).collect()
    }
}

/// Profile and title.
type Who = (String, String);

#[derive(Debug, PartialEq)]
struct Seen {
    who: Who,
    what: What,
}

#[derive(Debug, PartialEq)]
enum What {
    Watched {
        from: i64,
        to: i64,
        dur: i64,
    },
    Did {
        kind: &'static str,
        at: i64,
        to: i64,
    },
}

const DID: [&str; 6] = [
    "pause",
    "seek_forward",
    "rewind",
    "resume",
    "abandon",
    "complete",
];

/// Someone watching, as last heard.
struct Viewer {
    who: Who,
    heard: Instant,
    pos: i64,
    dur: i64,
    /// Watched in one go from here.
    since: i64,
    paused: bool,
}

/// Tells watching from jumping, by how far the film got between two reports.
#[derive(Default)]
struct Following {
    viewers: HashMap<String, Viewer>,
    /// Where each of them last stopped, to know when they carry on from there.
    stops: HashMap<Who, i64>,
}

impl Viewer {
    fn did(&self, kind: &'static str, at: i64, to: i64, seen: &mut Vec<Seen>) {
        seen.push(Seen {
            who: self.who.clone(),
            what: What::Did { kind, at, to },
        });
    }

    /// What was watched in one go ends at `to`.
    fn watched(&self, to: i64, seen: &mut Vec<Seen>) {
        if to - self.since >= 1000 {
            seen.push(Seen {
                who: self.who.clone(),
                what: What::Watched {
                    from: self.since,
                    to,
                    dur: self.dur,
                },
            });
        }
    }
}

impl Following {
    fn report(&mut self, now: Instant, r: &Report, seen: &mut Vec<Seen>) {
        while let Some(quiet) = self.quietest(|v| now.duration_since(v.heard) > GONE_AFTER) {
            self.stop(&quiet, seen);
        }
        let who = (r.profile.to_string(), r.title.to_string());
        let key = [r.profile, r.session, r.title].join("\0");
        let pos = r.pos_ms;
        let Some(mut v) = self.viewers.remove(&key) else {
            let v = Viewer {
                who,
                heard: now,
                pos,
                dur: r.dur_ms,
                since: pos,
                paused: false,
            };
            let stopped = self.stops.remove(&v.who);
            if stopped.is_some_and(|at| (at - pos).abs() <= 15_000 && pos > 0) {
                v.did("resume", pos, pos, seen);
            }
            if r.ended {
                return v.did("complete", pos, pos, seen);
            }
            if self.viewers.len() >= MAX_VIEWERS {
                if let Some(quiet) = self.quietest(|_| true) {
                    self.stop(&quiet, seen);
                }
            }
            self.viewers.insert(key, v);
            return;
        };
        let passed = now.duration_since(v.heard).as_millis() as i64;
        let moved = pos - v.pos;
        // Reports come a little early or late.
        let jumped = moved > passed + (passed / 4).max(3000);
        if r.dur_ms > 0 {
            v.dur = r.dur_ms;
        }
        let back = if r.ended { moved < 0 } else { moved <= -1000 };
        if back || jumped {
            v.watched(v.pos, seen);
            let kind = if back { "rewind" } else { "seek_forward" };
            v.did(kind, v.pos, pos, seen);
            v.since = pos;
        }
        if r.ended {
            v.watched(pos, seen);
            v.did("complete", pos, pos, seen);
            self.stops.remove(&v.who);
            return;
        }
        let still = moved.abs() < 1000;
        if still && passed >= 5000 && !v.paused {
            v.did("pause", pos, pos, seen);
            v.paused = true;
        }
        v.paused &= still;
        v.heard = now;
        v.pos = pos;
        self.viewers.insert(key, v);
    }

    fn quietest(&self, among: impl Fn(&Viewer) -> bool) -> Option<String> {
        let some = self.viewers.iter().filter(|(_, v)| among(v));
        some.min_by_key(|(_, v)| v.heard).map(|(k, _)| k.clone())
    }

    fn stop(&mut self, key: &str, seen: &mut Vec<Seen>) {
        let Some(v) = self.viewers.remove(key) else {
            return;
        };
        v.watched(v.pos, seen);
        if v.dur > 0 && v.pos < v.dur * 9 / 10 {
            v.did("abandon", v.pos, v.pos, seen);
        }
        if self.stops.len() >= MAX_STOPS {
            self.stops.clear();
        }
        self.stops.insert(v.who, v.pos);
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_folder;
    use super::*;
    use shared::json::parse;

    const FILM: Report = Report {
        profile: "p1",
        session: "s1",
        title: "film",
        pos_ms: 0,
        dur_ms: 6_000_000,
        ended: false,
    };

    /// What a report adds: the kinds of events, and what was watched.
    fn told(seen: Vec<Seen>) -> (Vec<&'static str>, Vec<(i64, i64)>) {
        let (mut did, mut watched) = (Vec::new(), Vec::new());
        for s in seen {
            match s.what {
                What::Did { kind, .. } => did.push(kind),
                What::Watched { from, to, .. } => watched.push((from, to)),
            }
        }
        (did, watched)
    }

    #[test]
    fn watching_is_told_from_jumping() {
        let mut f = Following::default();
        let t0 = Instant::now();
        let mut at = |s: u64, pos_ms: i64, ended: bool| {
            let mut seen = Vec::new();
            let r = Report {
                pos_ms,
                ended,
                ..FILM
            };
            f.report(t0 + Duration::from_secs(s), &r, &mut seen);
            told(seen)
        };
        let nothing = (vec![], vec![]);
        assert_eq!(at(0, 0, false), nothing);
        assert_eq!(at(10, 10_000, false), nothing);
        assert_eq!(at(30, 10_000, false), (vec!["pause"], vec![]));
        assert_eq!(at(40, 20_000, false), nothing);
        let jump = (vec!["seek_forward"], vec![(0, 20_000)]);
        assert_eq!(at(42, 600_000, false), jump);
        // Nothing was watched between the jump and going back.
        assert_eq!(at(52, 590_000, false), (vec!["rewind"], vec![]));
        let end = (vec!["complete"], vec![(590_000, 600_000)]);
        assert_eq!(at(62, 600_000, true), end);
    }

    #[test]
    fn going_quiet_is_giving_up_and_coming_back_is_carrying_on() {
        let mut f = Following::default();
        let t0 = Instant::now();
        let mut at = |after: Duration, profile: &str, session: &str, pos_ms: i64| {
            let mut seen = Vec::new();
            let r = Report {
                profile,
                session,
                pos_ms,
                ..FILM
            };
            f.report(t0 + after, &r, &mut seen);
            told(seen)
        };
        at(Duration::ZERO, "p1", "a", 100_000);
        at(Duration::from_secs(10), "p1", "a", 110_000);
        let (did, watched) = at(GONE_AFTER * 2, "p1", "b", 107_000);
        assert_eq!(did, ["abandon", "resume"]);
        assert_eq!(watched, [(100_000, 110_000)]);
        // One viewer's stop isn't another's.
        assert!(at(GONE_AFTER * 2, "p2", "c", 110_000).0.is_empty());
    }

    #[test]
    fn habits_are_kept_only_for_those_who_ask_and_go_when_deleted() {
        let dir = test_folder();
        let book = Arc::new(Book::open(&dir));
        let h = Habits::new(book.clone());
        let live = |profile: &str| {
            let t0 = Instant::now();
            for i in 0..=60 {
                let r = Report {
                    profile,
                    pos_ms: i * 10_000,
                    dur_ms: 600_000,
                    ended: i == 60,
                    ..FILM
                };
                h.progress(t0 + Duration::from_secs(i as u64 * 10), &r);
            }
            // Straight to the end isn't ten minutes watched.
            for (s, pos_ms) in [(0, 0), (1, 600_000)] {
                let r = Report {
                    profile,
                    title: "other",
                    pos_ms,
                    dur_ms: 600_000,
                    ended: s == 1,
                    ..FILM
                };
                h.progress(t0 + Duration::from_secs(s), &r);
            }
            h.choice(profile, "film", "audio", "eng|aac", true);
            h.choice(profile, "film2", "audio", "eng|aac", false);
            h.choice(profile, "film", "video", "x", true);
            h.searched(profile, false);
            h.searched(profile, true);
            h.looked_at(profile, "film");
            h.looked_at(profile, "never-played");
            book.catch_up();
        };
        let nothing = |v: &Value| {
            let empty = |k: &str| v.get(k).unwrap().arr().is_empty();
            empty("titles") && empty("choices") && v.get("browsing").unwrap().n("pages") == 0.0
        };
        live("p1");
        assert!(nothing(&h.to_json("p1", None)));

        let ask = |p: &str| {
            let on = format!(r#"{{"profile":"{p}","viewing":true}}"#);
            book.change(&parse(&on).unwrap()).unwrap();
        };
        ask("p1");
        live("p1");
        live("p2");
        let v = h.to_json("p1", Some("film"));
        let titles = v.get("titles").unwrap().arr();
        let title = |t: &str| titles.iter().find(|r| r.s("title") == t).unwrap();
        let (film, other) = (title("film"), title("other"));
        assert_eq!((film.n("watched_ms"), film.n("complete")), (600_000.0, 1.0));
        assert_eq!(other.n("watched_ms"), 0.0);
        assert_eq!((other.n("seek_forward"), other.n("complete")), (1.0, 1.0));
        let heat = v.get("heatmap").unwrap().arr();
        assert_eq!(heat.len(), 50);
        assert!(heat.iter().all(|c| c.num() == Some(1.0)), "{heat:?}");
        let choices = v.get("choices").unwrap().arr();
        assert_eq!(choices.len(), 1, "{choices:?}");
        assert_eq!((choices[0].n("picked"), choices[0].n("auto")), (1.0, 1.0));
        let b = v.get("browsing").unwrap();
        assert_eq!((b.n("searches"), b.n("empty_searches")), (2.0, 1.0));
        assert_eq!((b.n("pages"), b.n("opened_not_played")), (2.0, 1.0));
        assert!(nothing(&h.to_json("p2", None)));

        // Asking, and what was kept, outlive a restart. Deleting one leaves the other.
        ask("p2");
        live("p2");
        book.delete(false, true, Some("p1")).unwrap();
        let h = Habits::new(Arc::new(Book::open(&dir)));
        assert!(nothing(&h.to_json("p1", None)));
        assert!(!nothing(&h.to_json("p2", None)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
