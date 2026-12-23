//! Weeks of playings: a line for each one that ended, and how each version of each app does.
//!
//! A line has no title, no path and no device. A playing that stopped reporting is kept as
//! `unfinished`; when its last report comes after all, that takes the line's place.

use super::book::Book;
use super::{add, percentile, share, today};
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{params, params_from_iter, Connection, Row};
use shared::json::Value;
use std::collections::{BTreeMap, HashSet};

/// Something a line keeps: how it goes into the database and comes out again. Unknown is
/// empty there, and stays unknown.
trait Fact: Sized {
    const SQL: &'static str;
    fn put(&self) -> ToSqlOutput<'_>;
    fn take(row: &Row, name: &str) -> rusqlite::Result<Self>;
}

impl Fact for String {
    const SQL: &'static str = "TEXT";
    fn put(&self) -> ToSqlOutput<'_> {
        ToSqlOutput::Borrowed(match self.as_str() {
            "" => ValueRef::Null,
            s => s.into(),
        })
    }
    fn take(row: &Row, name: &str) -> rusqlite::Result<Self> {
        Ok(row.get::<_, Option<String>>(name)?.unwrap_or_default())
    }
}

impl Fact for i64 {
    const SQL: &'static str = "INTEGER";
    fn put(&self) -> ToSqlOutput<'_> {
        (*self).into()
    }
    fn take(row: &Row, name: &str) -> rusqlite::Result<Self> {
        Ok(row.get::<_, Option<i64>>(name)?.unwrap_or(0))
    }
}

impl Fact for Option<i64> {
    const SQL: &'static str = "INTEGER";
    fn put(&self) -> ToSqlOutput<'_> {
        self.map_or(ToSqlOutput::Borrowed(ValueRef::Null), Into::into)
    }
    fn take(row: &Row, name: &str) -> rusqlite::Result<Self> {
        row.get(name)
    }
}

impl Fact for bool {
    const SQL: &'static str = "INTEGER";
    fn put(&self) -> ToSqlOutput<'_> {
        (*self).into()
    }
    fn take(row: &Row, name: &str) -> rusqlite::Result<Self> {
        Ok(row.get::<_, Option<bool>>(name)?.unwrap_or(false))
    }
}

/// Makes the struct below, its columns, and its way in and out of the database, so that each
/// fact is written down once: a new one is one new line.
macro_rules! facts {
    ($(#[$about:meta])* $name:ident { $($(#[$doc:meta])* $fact:ident: $type:ty,)* }) => {
        $(#[$about])*
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct $name { $($(#[$doc])* pub $fact: $type,)* }

        impl $name {
            const COLUMNS: &'static [(&'static str, &'static str)] =
                &[$((stringify!($fact), <$type as Fact>::SQL)),*];

            fn put(&self) -> Vec<ToSqlOutput<'_>> {
                vec![$(self.$fact.put()),*]
            }

            fn take(row: &Row) -> rusqlite::Result<$name> {
                Ok($name { $($fact: Fact::take(row, stringify!($fact))?,)* })
            }
        }
    };
}

facts! {
    /// One playing that ended.
    Played {
        /// When it was written down.
        day: i64,
        /// The app's id for it.
        attempt: String,
        /// False: the app stopped reporting before it said how it ended.
        final_report: bool,
        /// This server's version, and which build of it.
        engine_version: String,
        engine_build: String,
        platform: String,
        app_version: String,
        /// `local_core`, `cloud_core` or `http`; `not_started` or `unknown` when it never got there.
        source: String,
        outcome: String,
        cause: String,
        startup_ms: Option<i64>,
        stalls: i64,
        stall_ms: i64,
        seeks: i64,
        errors: i64,
        reconnects: i64,
        /// How long the last seek took to show a picture.
        seek_ms: Option<i64>,
        /// How long it ran after the first picture.
        played_ms: Option<i64>,
        /// How long the server took to open the film, and whether it had it ready.
        open_ms: Option<i64>,
        warmth: String,
        /// Bytes a second, and how often the network was in trouble.
        network_rate: Option<i64>,
        network_trouble: Option<i64>,
        buffer_ahead_ms: Option<i64>,
        frames_shown: Option<i64>,
        frames_dropped: Option<i64>,
        video_decoder: String,
        audio_path: String,
        /// How TorBox did for the server: its mean wait for an answer, silences cut off,
        /// changes of server, and lines picked up again. The app's own are `reconnects`.
        upstream_first_byte_ms: Option<i64>,
        upstream_timeouts: Option<i64>,
        upstream_fallbacks: Option<i64>,
        upstream_reconnects: Option<i64>,
    }
}

/// Makes the table, or gives an older one the columns it lacks.
pub fn make_table(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS attempts(day INTEGER NOT NULL)")?;
    let have: HashSet<String> = db
        .prepare("SELECT name FROM pragma_table_info('attempts')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for (name, sql) in Played::COLUMNS.iter().filter(|(n, _)| !have.contains(*n)) {
        db.execute_batch(&format!("ALTER TABLE attempts ADD COLUMN {name} {sql}"))?;
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS attempts_day ON attempts(day);
         CREATE UNIQUE INDEX IF NOT EXISTS attempts_id ON attempts(attempt);",
    )
}

fn insert(db: &Connection, p: &Played) -> rusqlite::Result<usize> {
    let names: Vec<&str> = Played::COLUMNS.iter().map(|(name, _)| *name).collect();
    let marks = vec!["?"; names.len()].join(",");
    // The day stays the one it was first written down on.
    let again: Vec<String> = names[1..]
        .iter()
        .map(|n| format!("{n} = excluded.{n}"))
        .collect();
    let sql = format!(
        "INSERT INTO attempts({}) VALUES ({marks}) ON CONFLICT(attempt) DO UPDATE SET {}
         WHERE attempts.final_report IS NOT 1 OR excluded.final_report = 1",
        names.join(","),
        again.join(",")
    );
    db.execute(&sql, params_from_iter(p.put()))
}

/// Which build of the server this is: when its program file was made, in unix seconds.
/// Builds of one version share the version.
pub fn engine_build() -> &'static str {
    static MADE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MADE.get_or_init(|| {
        let file = std::env::current_exe().and_then(std::fs::metadata);
        let made = file.and_then(|m| m.modified()).ok();
        let since = made.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        since.map_or(String::new(), |d| d.as_secs().to_string())
    })
}

/// Fewest recent plays on a platform before failed starts are worth a warning.
const WARN_FROM: usize = 10;
/// Fewest plays on each side before two versions are compared.
const COMPARE_FROM: usize = 20;

/// The plays of one version of an app, on one platform, from one kind of source.
struct Group<'a> {
    version: &'a str,
    platform: &'a str,
    source: &'a str,
    plays: Vec<&'a Played>,
}

impl Group<'_> {
    fn all<'a>(plays: &'a [Played]) -> Vec<Group<'a>> {
        let mut by: BTreeMap<_, Vec<&Played>> = BTreeMap::new();
        for p in plays {
            let who = (&*p.app_version, &*p.platform, &*p.source);
            by.entry(who).or_default().push(p);
        }
        by.into_iter()
            .map(|((version, platform, source), plays)| Group {
                version,
                platform,
                source,
                plays,
            })
            .collect()
    }

    fn sorted(&self, fact: impl Fn(&Played) -> Option<i64>) -> Vec<i64> {
        let mut known: Vec<i64> = self.plays.iter().filter_map(|p| fact(p)).collect();
        known.sort_unstable();
        known
    }

    fn sum(&self, fact: impl Fn(&Played) -> i64) -> i64 {
        self.plays.iter().map(|p| fact(p)).sum()
    }

    /// How many plays there are of each `name`.
    fn count(&self, name: impl Fn(&Played) -> &str) -> Value {
        let mut by: BTreeMap<&str, i64> = BTreeMap::new();
        for p in &self.plays {
            *by.entry(name(p)).or_default() += 1;
        }
        let mut v = Value::obj();
        for (name, n) in by {
            v.push(name, n);
        }
        v
    }

    fn failed_starts(&self) -> f64 {
        failed_starts(&self.plays) as f64 / self.plays.len().max(1) as f64
    }

    fn to_json(&self) -> Value {
        let mut g = Value::obj();
        g.push("app_version", self.version);
        g.push("platform", self.platform);
        g.push("source", self.source);
        g.push("attempts", self.plays.len());
        g.push("outcomes", self.count(|p| &p.outcome));
        for (name, times) in [
            ("startup", self.sorted(|p| p.startup_ms)),
            ("seek", self.sorted(|p| p.seek_ms)),
            ("engine_open", self.sorted(|p| p.open_ms)),
            ("buffer_ahead", self.sorted(|p| p.buffer_ahead_ms)),
            (
                "upstream_first_byte",
                self.sorted(|p| p.upstream_first_byte_ms),
            ),
        ] {
            if !times.is_empty() {
                g.push(&format!("{name}_p50_ms"), percentile(&times, 50));
                g.push(&format!("{name}_p90_ms"), percentile(&times, 90));
            }
        }
        let stalled = self.sum(|p| p.stall_ms);
        g.push("stalls", self.sum(|p| p.stalls));
        g.push("stall_ms", stalled);
        let played = self.sum(|p| p.played_ms.unwrap_or(0));
        if played > 0 {
            g.push("rebuffer_ratio", share(stalled, played + stalled));
        }
        let rates = self.sorted(|p| p.network_rate);
        if !rates.is_empty() {
            g.push("network_rate_p10", percentile(&rates, 10));
            g.push("network_rate_p50", percentile(&rates, 50));
        }
        let fallbacks = self.sorted(|p| p.upstream_fallbacks);
        if !fallbacks.is_empty() {
            let any = fallbacks.iter().filter(|&&n| n > 0).count();
            g.push("upstream_fallback_attempts", any);
        }
        // Over the plays that told both.
        let both = |p: &Played| p.frames_shown.zip(p.frames_dropped).unwrap_or_default();
        let (shown, dropped) = (self.sum(|p| both(p).0), self.sum(|p| both(p).1));
        if shown + dropped > 0 {
            g.push("dropped_frame_ratio", share(dropped, shown + dropped));
        }
        g.push(
            "engine_versions",
            self.count(|p| match p.engine_version.as_str() {
                "" => "unknown",
                v => v,
            }),
        );
        g
    }
}

fn failed_starts(plays: &[&Played]) -> usize {
    let failed = plays.iter().filter(|p| p.outcome == "failed_start");
    failed.count()
}

/// A dotted version, part by part: its number, and any text after it.
type Parts = Vec<(u64, String)>;

/// Orders `1.10.2` after `1.9`: numbers as numbers, the rest as text. A pre-release
/// (`2.0-beta`) comes before its release, as in [`crate::system::newer`].
fn version_order(v: &str) -> (Parts, bool, Parts) {
    let parts = |s: &str| -> Parts {
        s.split(['.', '-', '+'])
            .map(|p| {
                let n: String = p.chars().take_while(char::is_ascii_digit).collect();
                (n.parse().unwrap_or(0), p[n.len()..].to_string())
            })
            .collect()
    };
    match v.split_once('-') {
        Some((main, pre)) => (parts(main), false, parts(pre)),
        None => (parts(v), true, Vec::new()),
    }
}

/// On each platform and source, the newest version against the one before. Worse is: starts a
/// quarter slower and by 300 ms at least, or 5 in 100 more that never start. With too few
/// plays it says so instead of guessing.
fn compare(groups: &[Group]) -> Vec<Value> {
    let mut by: BTreeMap<_, Vec<&Group>> = BTreeMap::new();
    for g in groups {
        by.entry((g.platform, g.source)).or_default().push(g);
    }
    let mut out = Vec::new();
    for ((platform, source), mut versions) in by {
        versions.sort_by_key(|g| version_order(g.version));
        let [.., old, new] = versions[..] else {
            continue;
        };
        let mut o = Value::obj();
        o.push("platform", platform);
        o.push("source", source);
        o.push("version", new.version);
        o.push("against", old.version);
        out.push(o);
        let o = out.last_mut().unwrap();
        if new.plays.len().min(old.plays.len()) < COMPARE_FROM {
            o.push("verdict", "not_enough_data");
            continue;
        }
        let mut found: Vec<Value> = Vec::new();
        let (was, is) = (old.sorted(|p| p.startup_ms), new.sorted(|p| p.startup_ms));
        if was.len().min(is.len()) >= COMPARE_FROM {
            let (a, b) = (percentile(&was, 50), percentile(&is, 50));
            if b * 4 > a * 5 && b - a >= 300 {
                found.push(format!("startup median {a} ms -> {b} ms").into());
            }
        }
        let (a, b) = (old.failed_starts() * 100.0, new.failed_starts() * 100.0);
        if b - a >= 5.0 {
            found.push(format!("failed starts {a:.0}% -> {b:.0}%").into());
        }
        o.push("verdict", if found.is_empty() { "ok" } else { "worse" });
        o.push("findings", found);
    }
    out
}

/// What deserves a line at the top of the page. Each says what was seen, not why.
fn warnings(plays: &[Played], compared: &[Value], dropped: i64, refused: i64) -> Vec<Value> {
    let mut out = Vec::new();
    let mut warn = |level: &str, message: String| {
        let mut o = Value::obj();
        o.push("level", level);
        o.push("message", message);
        out.push(o);
    };
    let mut lately: BTreeMap<&str, Vec<&Played>> = BTreeMap::new();
    for p in plays.iter().filter(|p| p.day >= today() - 1) {
        lately.entry(&p.platform).or_default().push(p);
    }
    for (platform, plays) in lately {
        let (n, failed) = (plays.len(), failed_starts(&plays));
        if n >= WARN_FROM && failed * 5 >= n {
            warn(
                "err",
                format!("{failed} of {n} plays on {platform} didn't start in the last two days"),
            );
        }
    }
    for c in compared.iter().filter(|c| c.s("verdict") == "worse") {
        let (platform, new, old) = (c.s("platform"), c.s("version"), c.s("against"));
        warn("", format!("{platform} {new} looks worse than {old}"));
    }
    if dropped > 0 {
        warn(
            "",
            format!("{dropped} journal lines dropped (the disk was slow)"),
        );
    }
    if refused > 0 {
        warn(
            "err",
            format!("{refused} journal lines not saved (the database refused them)"),
        );
    }
    out
}

impl Book {
    /// Writes down a playing that ended.
    pub fn played(&self, mut p: Played) {
        if self.keeps_plays() {
            p.day = today();
            self.write(move |db| insert(db, &p));
        }
    }

    /// How each version of each app does, and what is wrong with it.
    pub fn health(&self) -> Value {
        let plays = self.find("SELECT * FROM attempts", [], Played::take);
        let groups = Group::all(&plays);
        let compared = compare(&groups);
        let (dropped, refused, why) = self.missing();
        let unfinished = plays.iter().filter(|p| p.outcome == "unfinished");
        let mut v = Value::obj();
        v.push("enabled", self.is_open());
        v.push("settings", self.settings().to_json());
        v.push("dropped", dropped);
        v.push("write_failures", refused);
        add(
            &mut v,
            "last_write_error",
            Some(why).filter(|w| !w.is_empty()),
        );
        let told: Vec<Value> = groups.iter().map(Group::to_json).collect();
        v.push("groups", told);
        v.push("alerts", warnings(&plays, &compared, dropped, refused));
        v.push("regressions", compared);
        v.push("unfinished", unfinished.count());
        v
    }

    /// The lines themselves, newest first.
    pub fn attempts(&self, days: u32, limit: u32) -> Value {
        let sql = "SELECT * FROM attempts WHERE day >= ?1 ORDER BY day DESC, rowid DESC LIMIT ?2";
        let since = today() - i64::from(days.clamp(1, 3650)) + 1;
        let plays = self.find(sql, params![since, limit.clamp(1, 2000)], |row| {
            let mut o = Value::obj();
            for (name, _) in Played::COLUMNS {
                match row.get_ref(*name)? {
                    ValueRef::Integer(n) if *name == "final_report" => o.push(name, n != 0),
                    ValueRef::Integer(n) => o.push(name, n),
                    ValueRef::Text(t) if !t.is_empty() => {
                        o.push(name, String::from_utf8_lossy(t).into_owned())
                    }
                    _ => {}
                }
            }
            Ok(o)
        });
        let mut v = Value::obj();
        v.push("attempts", plays);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_folder;
    use super::*;

    fn played(version: &str, outcome: &str, startup_ms: Option<i64>) -> Played {
        Played {
            day: today(),
            platform: "tv".into(),
            app_version: version.into(),
            source: "local_core".into(),
            outcome: outcome.into(),
            startup_ms,
            played_ms: Some(100_000),
            stall_ms: 1_000,
            ..Played::default()
        }
    }

    #[test]
    fn plays_are_told_per_version_and_can_be_turned_off_and_deleted() {
        let dir = test_folder();
        let book = Book::open(&dir);
        for (ms, outcome) in [(800, "closed"), (1200, "ended"), (3000, "closed")] {
            book.played(played("1.0", outcome, Some(ms)));
        }
        book.played(played("1.0", "failed_start", None));
        book.catch_up();
        let h = book.health();
        let g = &h.get("groups").unwrap().arr()[0];
        assert_eq!(g.n("attempts"), 4.0);
        assert_eq!(g.get("outcomes").unwrap().n("failed_start"), 1.0);
        let starts = (g.n("startup_p50_ms"), g.n("startup_p90_ms"));
        assert_eq!(starts, (1200.0, 3000.0));
        assert_eq!(g.n("rebuffer_ratio"), 0.0099);

        let ask = |text: &str| book.change(&shared::json::parse(text).unwrap());
        ask(r#"{"diagnostics":false}"#).unwrap();
        book.played(Played::default());
        book.catch_up();
        let h = book.health();
        assert_eq!(h.get("groups").unwrap().arr()[0].n("attempts"), 4.0);
        book.delete_plays().unwrap();
        assert!(book.health().get("groups").unwrap().arr().is_empty());
        assert!(ask(r#"{"keep_diagnostics_days":0}"#).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_newer_version_is_called_worse_only_with_enough_plays() {
        let mut plays = Vec::new();
        for _ in 0..25 {
            plays.push(played("1.9", "closed", Some(1000)));
            plays.push(played("1.10", "closed", Some(2000)));
        }
        plays.extend((0..5).map(|_| played("1.10", "failed_start", None)));
        let c = &compare(&Group::all(&plays))[0];
        assert_eq!((c.s("version"), c.s("verdict")), ("1.10", "worse"));
        assert_eq!(c.get("findings").unwrap().arr().len(), 2);
        // The newest has only five plays.
        plays.extend((0..5).map(|_| played("2.0-beta", "closed", Some(500))));
        let c = &compare(&Group::all(&plays))[0];
        assert_eq!(
            (c.s("version"), c.s("verdict")),
            ("2.0-beta", "not_enough_data")
        );
        plays.retain(|p| p.app_version == "1.9");
        assert!(compare(&Group::all(&plays)).is_empty());
    }

    #[test]
    fn versions_are_ordered_by_number_with_pre_releases_first() {
        for (old, new) in [
            ("2.0-beta", "2.0"),
            ("1.9", "1.10.2"),
            ("2.0.3-dev.86", "2.0.3-dev.92"),
        ] {
            assert!(version_order(old) < version_order(new), "{old} < {new}");
        }
    }

    #[test]
    fn warnings_need_enough_recent_failures() {
        let some = |n: usize, day: i64, outcome: &str| -> Vec<Played> {
            let mut p = played("1", outcome, None);
            p.day = day;
            vec![p; n]
        };
        let failed = "failed_start";
        let mut plays = some(8, today(), "closed");
        plays.extend(some(2, today(), failed));
        let w = warnings(&plays, &[], 0, 0);
        assert_eq!(w.len(), 1);
        assert!(w[0].s("message").starts_with("2 of 10 plays on tv"));
        // Old failures and too few plays say nothing.
        assert!(warnings(&some(10, today() - 5, failed), &[], 0, 0).is_empty());
        assert!(warnings(&some(5, today(), failed), &[], 0, 0).is_empty());
        assert_eq!(warnings(&[], &[], 3, 0).len(), 1);
        assert_eq!(warnings(&[], &[], 0, 2)[0].s("level"), "err");
    }

    #[test]
    fn an_older_database_keeps_its_lines_and_gains_the_new_columns() {
        let dir = test_folder();
        Connection::open(dir.join("telemetry.db"))
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE attempts(day INTEGER NOT NULL, platform TEXT, app_version TEXT,
                 source TEXT, outcome TEXT, cause TEXT, startup_ms INTEGER, stalls INTEGER,
                 stall_ms INTEGER, seeks INTEGER, errors INTEGER, reconnects INTEGER,
                 seek_ms INTEGER, played_ms INTEGER, open_ms INTEGER, warmth TEXT,
                 shadow_read_ahead TEXT);
                 INSERT INTO attempts(day, platform, app_version, source, outcome)
                 VALUES ({}, 'tv', '1.0', 'local_core', 'closed');",
                today()
            ))
            .unwrap();
        let book = Book::open(&dir);
        book.played(Played {
            attempt: "attempt-new-1".into(),
            final_report: true,
            engine_version: "2.0".into(),
            network_rate: Some(4_000_000),
            upstream_first_byte_ms: Some(1400),
            upstream_fallbacks: Some(1),
            upstream_reconnects: Some(2),
            ..played("1.0", "closed", None)
        });
        book.catch_up();
        let v = book.attempts(30, 10);
        let rows = v.get("attempts").unwrap().arr();
        assert_eq!(rows.len(), 2, "{rows:?}");
        let (new, old) = (&rows[0], &rows[1]);
        // What the old line never had stays unknown, not 0.
        for k in [
            "attempt",
            "network_rate",
            "engine_version",
            "upstream_fallbacks",
        ] {
            assert!(old.get(k).is_none() && new.get(k).is_some(), "{k}");
        }
        assert_eq!(new.n("upstream_reconnects"), 2.0);
        let h = book.health();
        let g = &h.get("groups").unwrap().arr()[0];
        let e = g.get("engine_versions").unwrap();
        assert_eq!((e.n("unknown"), e.n("2.0")), (1.0, 1.0), "{}", g.to_json());
        assert_eq!(g.n("network_rate_p50"), 4_000_000.0);
        assert_eq!(g.n("upstream_first_byte_p50_ms"), 1400.0);
        assert_eq!(g.n("upstream_fallback_attempts"), 1.0);
        drop(book);
        let again = Book::open(&dir).attempts(30, 10);
        assert_eq!(again.get("attempts").unwrap().arr().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_late_last_report_takes_the_unfinished_lines_place_and_never_the_reverse() {
        let dir = test_folder();
        let book = Book::open(&dir);
        let line = |id: &str, outcome: &str, last: bool| {
            book.played(Played {
                attempt: id.into(),
                final_report: last,
                ..played("1", outcome, None)
            })
        };
        line("attempt-a-0001", "unfinished", false);
        line("attempt-a-0001", "closed", true);
        line("attempt-b-0002", "ended", true);
        line("attempt-b-0002", "unfinished", false);
        book.catch_up();
        let v = book.attempts(30, 10);
        let rows = v.get("attempts").unwrap().arr();
        let told: Vec<_> = rows
            .iter()
            .map(|r| (r.s("attempt"), r.s("outcome")))
            .collect();
        assert_eq!(
            told,
            [("attempt-b-0002", "ended"), ("attempt-a-0001", "closed")]
        );
        let last = |r: &Value| r.get("final_report").and_then(Value::bool);
        assert!(rows.iter().all(|r| last(r) == Some(true)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
