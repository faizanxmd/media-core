//! Local telemetry: playback health over weeks, and (only for profiles that opt in) how films
//! are watched. Everything stays in `<state>/v2/telemetry.db`; nothing is sent anywhere.
//!
//! - **Playback health** (on unless turned off): one row per finished attempt from the apps'
//!   diagnostics: day, platform, app version, source (local, cloud, HTTP), outcome, cause and
//!   timings. No title, path or device id.
//! - **Viewing** (off unless a profile opts in): watched intervals and pause, seek, rewind,
//!   resume, abandonment and completion, worked out from the progress reports the apps send
//!   anyway, keyed by profile and item id, dated by day only.
//!
//! Writes go through a bounded queue to one background thread: a full queue drops the row
//! (and counts it), so a slow disk never holds up a progress report or playback. Old rows go
//! after `keep_*_days`; deleting is immediate.

use crate::json::{self, Value};
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Rows waiting for the writer before new ones are dropped.
const QUEUE: usize = 1024;
/// Progress tracks kept at once (one per playing session).
const MAX_TRACKS: usize = 64;
/// A session not heard from in this long has stopped.
const IDLE: Duration = Duration::from_secs(15 * 60);
/// How often old rows are pruned.
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);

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
    fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("diagnostics", self.diagnostics);
        v.push(
            "viewing_profiles",
            self.viewing_profiles
                .iter()
                .map(|p| Value::from(p.as_str()))
                .collect::<Vec<_>>(),
        );
        v.push("keep_diagnostics_days", self.keep_diagnostics_days as i64);
        v.push("keep_viewing_days", self.keep_viewing_days as i64);
        v
    }

    fn from_json(v: &Value) -> Settings {
        let d = Settings::default();
        let days = |k: &str, def: u32| {
            v.get(k)
                .and_then(Value::num)
                .map_or(def, |n| n.clamp(1.0, 3650.0) as u32)
        };
        Settings {
            diagnostics: v.get("diagnostics").and_then(Value::bool).unwrap_or(true),
            viewing_profiles: v
                .get("viewing_profiles")
                .map(Value::arr)
                .unwrap_or_default()
                .iter()
                .filter_map(|p| p.str().map(str::to_string))
                .collect(),
            keep_diagnostics_days: days("keep_diagnostics_days", d.keep_diagnostics_days),
            keep_viewing_days: days("keep_viewing_days", d.keep_viewing_days),
        }
    }
}

/// One finished playback attempt, as playback health keeps it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttemptRow {
    pub platform: String,
    pub app_version: String,
    pub source: String,
    pub outcome: String,
    pub cause: String,
    pub startup_ms: Option<i64>,
    pub stalls: i64,
    pub stall_ms: i64,
    pub seeks: i64,
    pub errors: i64,
    pub reconnects: i64,
    /// The last seek's time to a picture, when there was one.
    pub seek_ms: Option<i64>,
    /// How long it ran after the first picture (none: it never showed one).
    pub played_ms: Option<i64>,
    /// The engine's OPEN to manifest, and whether the film was parsed already.
    pub open_ms: Option<i64>,
    pub warmth: String,
    /// What the shadow read-ahead rule would have done (`coreplayer::engine::diag`).
    pub shadow_read_ahead: String,
}

struct HealthRow {
    day: i64,
    version: String,
    platform: String,
    source: String,
    outcome: String,
    startup_ms: Option<i64>,
    stall_ms: i64,
    stalls: i64,
    seek_ms: Option<i64>,
    played_ms: Option<i64>,
    open_ms: Option<i64>,
    shadow: String,
}

fn health_rows(c: &Connection) -> Vec<HealthRow> {
    c.prepare(
        "SELECT app_version, platform, source, outcome, startup_ms, stalls, stall_ms, seek_ms,
         played_ms, open_ms, day, shadow_read_ahead FROM attempts",
    )
    .and_then(|mut st| {
        st.query_map([], |r| {
            let s = |i| r.get::<_, Option<String>>(i).map(Option::unwrap_or_default);
            Ok(HealthRow {
                version: s(0)?,
                platform: s(1)?,
                source: s(2)?,
                outcome: s(3)?,
                startup_ms: r.get(4)?,
                stalls: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                stall_ms: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                seek_ms: r.get(7)?,
                played_ms: r.get(8)?,
                open_ms: r.get(9)?,
                day: r.get(10)?,
                shadow: s(11)?,
            })
        })?
        .collect()
    })
    .unwrap_or_default()
}

/// One version, platform and source's numbers.
#[derive(Debug, Default, PartialEq)]
struct GroupStats {
    attempts: usize,
    outcomes: Vec<(String, usize)>,
    starts: Vec<i64>,
    seeks: Vec<i64>,
    opens: Vec<i64>,
    stalls: i64,
    stall_ms: i64,
    played_ms: i64,
}

impl GroupStats {
    fn of(rs: &[&HealthRow]) -> GroupStats {
        let mut names: Vec<&str> = rs.iter().map(|r| r.outcome.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let sorted = |f: &dyn Fn(&HealthRow) -> Option<i64>| {
            let mut v: Vec<i64> = rs.iter().filter_map(|r| f(r)).collect();
            v.sort_unstable();
            v
        };
        GroupStats {
            attempts: rs.len(),
            outcomes: names
                .iter()
                .map(|o| (o.to_string(), rs.iter().filter(|r| r.outcome == *o).count()))
                .collect(),
            starts: sorted(&|r| r.startup_ms),
            seeks: sorted(&|r| r.seek_ms),
            opens: sorted(&|r| r.open_ms),
            stalls: rs.iter().map(|r| r.stalls).sum(),
            stall_ms: rs.iter().map(|r| r.stall_ms).sum(),
            played_ms: rs.iter().filter_map(|r| r.played_ms).sum(),
        }
    }

    fn count(&self, outcome: &str) -> usize {
        self.outcomes
            .iter()
            .find(|(o, _)| o == outcome)
            .map_or(0, |(_, n)| *n)
    }

    /// Attempts that failed before a picture, of all.
    fn failed_start_rate(&self) -> f64 {
        self.count("failed_start") as f64 / self.attempts.max(1) as f64
    }

    fn to_json(&self, ver: &str, plat: &str, src: &str) -> Value {
        let mut g = Value::obj();
        g.push("app_version", ver);
        g.push("platform", plat);
        g.push("source", src);
        g.push("attempts", self.attempts as i64);
        let mut outcomes = Value::obj();
        for (o, n) in &self.outcomes {
            outcomes.push(o, *n as i64);
        }
        g.push("outcomes", outcomes);
        for (name, v) in [
            ("startup", &self.starts),
            ("seek", &self.seeks),
            ("engine_open", &self.opens),
        ] {
            if !v.is_empty() {
                g.push(&format!("{name}_p50_ms"), pct(v, 50));
                g.push(&format!("{name}_p90_ms"), pct(v, 90));
            }
        }
        g.push("stalls", self.stalls);
        g.push("stall_ms", self.stall_ms);
        if self.played_ms > 0 {
            let r = self.stall_ms as f64 / (self.played_ms + self.stall_ms) as f64;
            g.push("rebuffer_ratio", (r * 10_000.0).round() / 10_000.0);
        }
        g
    }
}

/// The shadow read-ahead rule against what happened: for each decision it would have made,
/// how many attempts there were and how many stalled. A useful rule shows far more stalls
/// under `raise` than under `keep`; until the numbers say so it stays in shadow.
fn shadow_table(rows: &[HealthRow]) -> Value {
    let mut out = Value::obj();
    for d in ["raise", "hold", "keep", "unknown"] {
        let rs: Vec<&HealthRow> = rows.iter().filter(|r| r.shadow == d).collect();
        if rs.is_empty() {
            continue;
        }
        let mut o = Value::obj();
        o.push("attempts", rs.len() as i64);
        o.push("stalled", rs.iter().filter(|r| r.stalls > 0).count() as i64);
        out.push(d, o);
    }
    out
}

/// The next-episode prefetch rule against what viewers did: how often a prediction was
/// followed by the episode (precision), how many continuations it saw coming (recall), and
/// how long before the episode began it would have started fetching.
fn prefetch_table(c: &Connection) -> Value {
    let count = |e: &str| -> i64 {
        c.query_row(
            "SELECT COUNT(*) FROM shadow_prefetch WHERE event = ?1",
            [e],
            |r| r.get(0),
        )
        .unwrap_or(0)
    };
    let (predicted, hit, miss, continued) = (
        count("predicted"),
        count("hit"),
        count("miss"),
        count("continued"),
    );
    let mut o = Value::obj();
    o.push("predicted", predicted);
    o.push("hit", hit);
    o.push("miss", miss);
    o.push("continued", continued);
    if hit + miss > 0 {
        o.push(
            "precision",
            (hit as f64 / (hit + miss) as f64 * 100.0).round() / 100.0,
        );
    }
    if continued > 0 {
        o.push(
            "recall",
            (hit as f64 / continued as f64 * 100.0).round() / 100.0,
        );
    }
    let mut leads: Vec<i64> = c
        .prepare("SELECT lead_ms FROM shadow_prefetch WHERE event = 'hit'")
        .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect())
        .unwrap_or_default();
    if !leads.is_empty() {
        leads.sort_unstable();
        o.push("lead_ms_p50", pct(&leads, 50));
        o.push("lead_ms_p10", pct(&leads, 10));
    }
    o
}

/// Fewest recent attempts on a platform before its failure share can raise an alert.
pub const ALERT_MIN: usize = 10;

/// Problems worth a line at the top of System: many recent plays on one platform failing to
/// start (a fifth or more of at least `ALERT_MIN` in two days), a version flagged worse, or
/// telemetry rows dropped. Each says what it saw, not why.
fn alerts(rows: &[HealthRow], regs: &Value, dropped: u64, today: i64) -> Value {
    let mut out = Vec::new();
    let mut by: std::collections::BTreeMap<&str, (usize, usize)> = Default::default();
    for r in rows.iter().filter(|r| r.day >= today - 1) {
        let e = by.entry(r.platform.as_str()).or_default();
        e.0 += 1;
        e.1 += usize::from(r.outcome == "failed_start");
    }
    for (plat, (n, failed)) in by {
        if n >= ALERT_MIN && failed * 5 >= n {
            out.push(alert(
                "err",
                format!("{failed} of {n} plays on {plat} didn't start in the last two days"),
            ));
        }
    }
    for r in regs.arr().iter().filter(|r| r.s("verdict") == "worse") {
        out.push(alert(
            "",
            format!(
                "{} {} looks worse than {}",
                r.s("platform"),
                r.s("version"),
                r.s("against")
            ),
        ));
    }
    if dropped > 0 {
        out.push(alert(
            "",
            format!("{dropped} telemetry rows dropped (the disk was slow)"),
        ));
    }
    Value::Arr(out)
}

fn alert(level: &str, message: String) -> Value {
    let mut o = Value::obj();
    o.push("level", level);
    o.push("message", message);
    o
}

/// Fewest attempts on each side before two versions are compared.
pub const COMPARE_MIN: usize = 20;

/// `1.10.2` after `1.9`: numbers compared as numbers, the rest as text.
fn version_key(v: &str) -> Vec<(u64, String)> {
    v.split(['.', '-', '+'])
        .map(|p| {
            let n: String = p.chars().take_while(char::is_ascii_digit).collect();
            (n.parse().unwrap_or(0), p[n.len()..].to_string())
        })
        .collect()
}

/// For each platform and source, the newest version against the one before: worse startup
/// (median up by a quarter and at least 300 ms) or more failed starts (5 points more). Too
/// few attempts on either side says so instead of guessing.
fn regressions(stats: &[(String, String, String, GroupStats)]) -> Value {
    let mut pairs: std::collections::BTreeMap<(&str, &str), Vec<(&str, &GroupStats)>> =
        Default::default();
    for (ver, plat, src, st) in stats {
        pairs
            .entry((plat.as_str(), src.as_str()))
            .or_default()
            .push((ver.as_str(), st));
    }
    let mut out = Vec::new();
    for ((plat, src), mut vs) in pairs {
        if vs.len() < 2 {
            continue;
        }
        vs.sort_by_key(|(v, _)| version_key(v));
        let (new_v, new) = vs[vs.len() - 1];
        let (old_v, old) = vs[vs.len() - 2];
        let mut o = Value::obj();
        o.push("platform", plat);
        o.push("source", src);
        o.push("version", new_v);
        o.push("against", old_v);
        if new.attempts < COMPARE_MIN || old.attempts < COMPARE_MIN {
            o.push("verdict", "not_enough_data");
            out.push(o);
            continue;
        }
        let mut found = Vec::new();
        if new.starts.len() >= COMPARE_MIN && old.starts.len() >= COMPARE_MIN {
            let (a, b) = (pct(&old.starts, 50), pct(&new.starts, 50));
            if b * 4 > a * 5 && b - a >= 300 {
                found.push(Value::from(format!("startup median {a} ms -> {b} ms")));
            }
        }
        let (fa, fb) = (old.failed_start_rate(), new.failed_start_rate());
        if fb - fa >= 0.05 {
            found.push(Value::from(format!(
                "failed starts {:.0}% -> {:.0}%",
                fa * 100.0,
                fb * 100.0
            )));
        }
        o.push("verdict", if found.is_empty() { "ok" } else { "worse" });
        o.push("findings", found);
        out.push(o);
    }
    Value::Arr(out)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewEvent {
    pub kind: &'static str,
    pub pos_ms: i64,
    pub to_ms: i64,
}

enum Job {
    Attempt(i64, AttemptRow),
    Interval {
        day: i64,
        profile: String,
        title: String,
        start_ms: i64,
        end_ms: i64,
        dur_ms: i64,
    },
    Event {
        day: i64,
        profile: String,
        title: String,
        ev: ViewEvent,
    },
    /// A preference or browsing row: kind `audio`|`subtitle` (a track choice, `flag` =
    /// picked by the viewer) or `page`|`search` (`flag` = found something).
    Pref {
        day: i64,
        profile: String,
        kind: &'static str,
        title: String,
        value: String,
        flag: bool,
    },
    /// What the next-episode prefetch rule (shadow mode) saw: no titles or profiles.
    Shadow {
        day: i64,
        event: &'static str,
        lead_ms: i64,
    },
    Delete {
        diagnostics: bool,
        viewing: bool,
        profile: Option<String>,
    },
    Prune(Settings),
    Sync(SyncSender<()>),
}

/// Where one playing session stands, to tell watching from seeking.
#[derive(Clone, Debug)]
struct Track {
    profile: String,
    title: String,
    at: Instant,
    pos: i64,
    dur: i64,
    /// Where the current watched interval began.
    start: i64,
    paused: bool,
}

/// Works out watched intervals and viewing events from successive progress reports. Pure:
/// the caller says what time it is.
#[derive(Default)]
pub struct Viewing {
    tracks: HashMap<String, Track>,
    /// Where each (profile, title) last stopped, to see a resume.
    stopped: HashMap<(String, String), i64>,
}

/// What a progress report added: intervals `(start, end, dur)` and events.
#[derive(Debug, Default, PartialEq)]
pub struct Observed {
    pub intervals: Vec<(String, String, i64, i64, i64)>,
    pub events: Vec<(String, String, ViewEvent)>,
}

impl Viewing {
    fn close(&mut self, t: &Track, out: &mut Observed, end: i64) {
        if end - t.start >= 1000 {
            out.intervals
                .push((t.profile.clone(), t.title.clone(), t.start, end, t.dur));
        }
    }

    fn stop(&mut self, t: Track, out: &mut Observed) {
        self.close(&t, out, t.pos);
        if t.dur > 0 && t.pos < t.dur * 9 / 10 {
            out.events.push((
                t.profile.clone(),
                t.title.clone(),
                ViewEvent {
                    kind: "abandon",
                    pos_ms: t.pos,
                    to_ms: t.pos,
                },
            ));
        }
        if self.stopped.len() >= 256 {
            self.stopped.clear();
        }
        self.stopped.insert((t.profile, t.title), t.pos);
    }

    /// Sessions quiet for longer than `IDLE` stop here.
    pub fn sweep(&mut self, now: Instant) -> Observed {
        let mut out = Observed::default();
        let idle: Vec<String> = self
            .tracks
            .iter()
            .filter(|(_, t)| now.duration_since(t.at) > IDLE)
            .map(|(k, _)| k.clone())
            .collect();
        for k in idle {
            if let Some(t) = self.tracks.remove(&k) {
                self.stop(t, &mut out);
            }
        }
        out
    }

    /// One progress report: `session` (the app's playback session, or empty for old apps).
    #[allow(clippy::too_many_arguments)]
    pub fn report(
        &mut self,
        now: Instant,
        profile: &str,
        session: &str,
        title: &str,
        pos: i64,
        dur: i64,
        ended: bool,
    ) -> Observed {
        let mut out = self.sweep(now);
        let key = format!("{profile}\u{0}{session}\u{0}{title}");
        let ev = |kind, pos_ms, to_ms| {
            (
                profile.to_string(),
                title.to_string(),
                ViewEvent {
                    kind,
                    pos_ms,
                    to_ms,
                },
            )
        };
        let Some(mut t) = self.tracks.remove(&key) else {
            let resumed = self
                .stopped
                .remove(&(profile.to_string(), title.to_string()))
                .is_some_and(|p| (p - pos).abs() <= 15_000 && pos > 0);
            if resumed {
                out.events.push(ev("resume", pos, pos));
            }
            if ended {
                out.events.push(ev("complete", pos, pos));
                return out;
            }
            if self.tracks.len() >= MAX_TRACKS {
                // The quietest goes, stopped where it was.
                if let Some(k) = self
                    .tracks
                    .iter()
                    .min_by_key(|(_, t)| t.at)
                    .map(|(k, _)| k.clone())
                {
                    let old = self.tracks.remove(&k).unwrap();
                    self.stop(old, &mut out);
                }
            }
            self.tracks.insert(
                key,
                Track {
                    profile: profile.to_string(),
                    title: title.to_string(),
                    at: now,
                    pos,
                    dur,
                    start: pos,
                    paused: false,
                },
            );
            return out;
        };
        let dt = now.duration_since(t.at).as_millis() as i64;
        let dp = pos - t.pos;
        let tol = (dt / 4).max(3000);
        if dur > 0 {
            t.dur = dur;
        }
        if ended {
            if (0..=dt + tol).contains(&dp) {
                self.close(&t, &mut out, pos);
            } else {
                // A jump to the end: what came before it was watched, not the jump.
                self.close(&t, &mut out, t.pos);
                let kind = if dp < 0 { "rewind" } else { "seek_forward" };
                out.events.push(ev(kind, t.pos, pos));
            }
            out.events.push(ev("complete", pos, pos));
            self.stopped
                .remove(&(profile.to_string(), title.to_string()));
            return out;
        }
        if dp.abs() < 1000 {
            if dt >= 5000 && !t.paused {
                t.paused = true;
                out.events.push(ev("pause", pos, pos));
            }
        } else if dp < 0 {
            self.close(&t, &mut out, t.pos);
            out.events.push(ev("rewind", t.pos, pos));
            t.start = pos;
            t.paused = false;
        } else if dp > dt + tol {
            self.close(&t, &mut out, t.pos);
            out.events.push(ev("seek_forward", t.pos, pos));
            t.start = pos;
            t.paused = false;
        } else {
            t.paused = false;
        }
        t.at = now;
        t.pos = pos;
        self.tracks.insert(key, t);
        out
    }
}

pub struct Telemetry {
    path: Option<PathBuf>,
    settings_path: Option<PathBuf>,
    settings: Mutex<Settings>,
    tx: Option<SyncSender<Job>>,
    viewing: Mutex<Viewing>,
    prefetch: Mutex<crate::shadow::Prefetch>,
    dropped: Arc<AtomicU64>,
}

impl Default for Telemetry {
    /// Off: no state folder, nothing kept.
    fn default() -> Self {
        Telemetry {
            path: None,
            settings_path: None,
            settings: Mutex::default(),
            tx: None,
            viewing: Mutex::default(),
            prefetch: Mutex::default(),
            dropped: Arc::default(),
        }
    }
}

fn day_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64 / 86_400)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS attempts(day INTEGER NOT NULL, platform TEXT, app_version TEXT,
  source TEXT, outcome TEXT, cause TEXT, startup_ms INTEGER, stalls INTEGER, stall_ms INTEGER,
  seeks INTEGER, errors INTEGER, reconnects INTEGER, seek_ms INTEGER, played_ms INTEGER,
  open_ms INTEGER, warmth TEXT, shadow_read_ahead TEXT);
CREATE TABLE IF NOT EXISTS intervals(day INTEGER NOT NULL, profile TEXT NOT NULL,
  title TEXT NOT NULL, start_ms INTEGER, end_ms INTEGER, dur_ms INTEGER);
CREATE TABLE IF NOT EXISTS view_events(day INTEGER NOT NULL, profile TEXT NOT NULL,
  title TEXT NOT NULL, kind TEXT, pos_ms INTEGER, to_ms INTEGER);
CREATE TABLE IF NOT EXISTS prefs(day INTEGER NOT NULL, profile TEXT NOT NULL,
  kind TEXT NOT NULL, title TEXT NOT NULL, value TEXT NOT NULL, flag INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS shadow_prefetch(day INTEGER NOT NULL, event TEXT NOT NULL,
  lead_ms INTEGER);
CREATE INDEX IF NOT EXISTS prefs_p ON prefs(profile, kind);
CREATE INDEX IF NOT EXISTS intervals_pt ON intervals(profile, title);
CREATE INDEX IF NOT EXISTS events_pt ON view_events(profile, title);
";

impl Telemetry {
    /// Telemetry kept under `v2_dir`; off (`default`) if the database can't be made.
    pub fn open(v2_dir: &Path) -> Telemetry {
        let path = v2_dir.join("telemetry.db");
        let settings_path = v2_dir.join("telemetry.json");
        let settings = std::fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| json::parse(&s).ok())
            .map(|v| Settings::from_json(&v))
            .unwrap_or_default();
        let conn = match Connection::open(&path).and_then(|c| {
            c.execute_batch(SCHEMA)?;
            let _: String = c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
            Ok(c)
        }) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("core-engine: telemetry off: {e}");
                return Telemetry::default();
            }
        };
        let (tx, rx) = sync_channel(QUEUE);
        let first = settings.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-telemetry".into())
            .spawn(move || writer(conn, rx, first));
        if spawned.is_err() {
            return Telemetry::default();
        }
        Telemetry {
            path: Some(path),
            settings_path: Some(settings_path),
            settings: Mutex::new(settings),
            tx: Some(tx),
            viewing: Mutex::default(),
            prefetch: Mutex::default(),
            dropped: Arc::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    fn send(&self, job: Job) {
        if let Some(tx) = &self.tx {
            match tx.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Waits (a little) for what was queued to be written: for deletes and tests.
    pub fn flush(&self) {
        if let Some(tx) = &self.tx {
            let (done, wait) = sync_channel(1);
            if tx.send(Job::Sync(done)).is_ok() {
                let _ = wait.recv_timeout(Duration::from_secs(5));
            }
        }
    }

    /// A finished attempt, for playback health.
    pub fn attempt(&self, row: AttemptRow) {
        if lock(&self.settings).diagnostics {
            self.send(Job::Attempt(day_now(), row));
        }
    }

    /// A progress report: kept only for profiles that opted in to viewing history.
    pub fn progress(
        &self,
        profile: &str,
        session: &str,
        title: &str,
        pos_ms: i64,
        dur_ms: i64,
        ended: bool,
    ) {
        self.progress_at(
            Instant::now(),
            profile,
            session,
            title,
            pos_ms,
            dur_ms,
            ended,
        );
    }

    /// `progress`, saying what time it is.
    #[allow(clippy::too_many_arguments)]
    pub fn progress_at(
        &self,
        now: Instant,
        profile: &str,
        session: &str,
        title: &str,
        pos_ms: i64,
        dur_ms: i64,
        ended: bool,
    ) {
        if !self.enabled()
            || !lock(&self.settings)
                .viewing_profiles
                .iter()
                .any(|p| p == profile)
        {
            return;
        }
        let seen = lock(&self.viewing).report(now, profile, session, title, pos_ms, dur_ms, ended);
        self.write_observed(seen);
    }

    fn collecting(&self, profile: &str) -> bool {
        self.enabled()
            && lock(&self.settings)
                .viewing_profiles
                .iter()
                .any(|p| p == profile)
    }

    /// A sound or subtitle choice (`kind` `audio`|`subtitle`; `what` like `eng|aac` or
    /// `off`), and whether the viewer picked it rather than the player. Kept only for
    /// profiles with viewing history on.
    pub fn choice(&self, profile: &str, title: &str, kind: &str, what: &str, picked: bool) {
        let kind = match kind {
            "audio" => "audio",
            "subtitle" => "subtitle",
            _ => return,
        };
        if !self.collecting(profile) {
            return;
        }
        self.send(Job::Pref {
            day: day_now(),
            profile: profile.to_string(),
            kind,
            title: title.chars().take(512).collect(),
            value: what.chars().take(64).collect(),
            flag: picked,
        });
    }

    /// Browsing: a title's page opened (`page`, with its id), or a search made (`search`,
    /// with no title: what was typed is never kept), and whether it found anything. Kept
    /// only for profiles with viewing history on.
    pub fn browse(&self, profile: &str, kind: &str, title: &str, found: bool) {
        let (kind, title) = match kind {
            "page" => ("page", title.chars().take(512).collect()),
            "search" => ("search", String::new()),
            _ => return,
        };
        if !self.collecting(profile) {
            return;
        }
        self.send(Job::Pref {
            day: day_now(),
            profile: profile.to_string(),
            kind,
            title,
            value: String::new(),
            flag: found,
        });
    }

    /// Feeds the next-episode prefetch rule (shadow mode: it never fetches anything). Kept
    /// with playback health, as counts without titles. `next_of` names the episode after
    /// `id`, asked once per episode.
    pub fn prefetch(
        &self,
        profile: &str,
        id: &str,
        pos_ms: i64,
        dur_ms: i64,
        next_of: impl FnOnce() -> Option<String>,
    ) {
        self.prefetch_at(Instant::now(), profile, id, pos_ms, dur_ms, next_of);
    }

    /// `prefetch`, saying what time it is.
    pub fn prefetch_at(
        &self,
        now: Instant,
        profile: &str,
        id: &str,
        pos_ms: i64,
        dur_ms: i64,
        next_of: impl FnOnce() -> Option<String>,
    ) {
        if !self.enabled() || !lock(&self.settings).diagnostics {
            return;
        }
        let ev = lock(&self.prefetch).report(now, profile, id, pos_ms, dur_ms, next_of);
        self.write_prefetch(ev);
    }

    fn write_prefetch(&self, ev: Vec<crate::shadow::PrefetchEvent>) {
        use crate::shadow::PrefetchEvent as E;
        let day = day_now();
        for e in ev {
            let (event, lead_ms) = match e {
                E::Predicted => ("predicted", 0),
                E::Hit { lead } => ("hit", lead.as_millis() as i64),
                E::Miss => ("miss", 0),
                E::Continued => ("continued", 0),
            };
            self.send(Job::Shadow {
                day,
                event,
                lead_ms,
            });
        }
    }

    fn write_observed(&self, seen: Observed) {
        let day = day_now();
        for (profile, title, start_ms, end_ms, dur_ms) in seen.intervals {
            self.send(Job::Interval {
                day,
                profile,
                title,
                start_ms,
                end_ms,
                dur_ms,
            });
        }
        for (profile, title, ev) in seen.events {
            self.send(Job::Event {
                day,
                profile,
                title,
                ev,
            });
        }
    }

    /// Changes settings from an admin's request; answers the new settings.
    pub fn update(&self, b: &Value) -> Result<Settings, String> {
        let mut s = lock(&self.settings).clone();
        if let Some(d) = b.get("diagnostics").and_then(Value::bool) {
            s.diagnostics = d;
        }
        if let (p, Some(on)) = (b.s("profile"), b.get("viewing").and_then(Value::bool)) {
            if p.is_empty() {
                return Err("profile is needed with viewing".into());
            }
            s.viewing_profiles.retain(|x| x != p);
            if on {
                s.viewing_profiles.push(p.to_string());
            }
        }
        for (k, slot) in [
            ("keep_diagnostics_days", &mut s.keep_diagnostics_days),
            ("keep_viewing_days", &mut s.keep_viewing_days),
        ] {
            if let Some(n) = b.get(k).and_then(Value::num) {
                if !(1.0..=3650.0).contains(&n) {
                    return Err(format!("{k} must be 1-3650"));
                }
                *slot = n as u32;
            }
        }
        if let Some(path) = &self.settings_path {
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, s.to_json().to_json())
                .and_then(|_| std::fs::rename(&tmp, path))
                .map_err(|e| format!("couldn't save telemetry settings: {e}"))?;
        }
        *lock(&self.settings) = s.clone();
        self.send(Job::Prune(s.clone()));
        Ok(s)
    }

    /// Deletes kept rows now: playback health, viewing (one profile's, or all), or both.
    pub fn delete(&self, diagnostics: bool, viewing: bool, profile: Option<&str>) {
        if viewing {
            let mut v = lock(&self.viewing);
            match profile {
                Some(p) => {
                    v.tracks.retain(|_, t| t.profile != p);
                    v.stopped.retain(|(pp, _), _| pp != p);
                }
                None => *v = Viewing::default(),
            }
            lock(&self.prefetch).forget(profile);
        }
        self.send(Job::Delete {
            diagnostics,
            viewing,
            profile: profile.map(str::to_string),
        });
        self.flush();
    }

    fn read(&self) -> Option<Connection> {
        let c = Connection::open_with_flags(
            self.path.as_ref()?,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        let _ = c.busy_timeout(Duration::from_secs(2));
        Some(c)
    }

    /// Playback health by app version, platform and source: attempts, how they ended,
    /// startup and seek time (median and 90th percentile, ms), the engine's open time, the
    /// share of playing time spent stalled, and versions that look worse than the one before.
    pub fn health(&self) -> Value {
        let mut v = Value::obj();
        v.push("enabled", self.enabled());
        v.push("settings", self.settings().to_json());
        v.push("dropped", self.dropped.load(Ordering::Relaxed) as i64);
        let rows = self.read().map(|c| health_rows(&c)).unwrap_or_default();
        let mut by: std::collections::BTreeMap<(String, String, String), Vec<&HealthRow>> =
            Default::default();
        for r in &rows {
            by.entry((r.version.clone(), r.platform.clone(), r.source.clone()))
                .or_default()
                .push(r);
        }
        let mut groups: Vec<Value> = Vec::new();
        let mut stats: Vec<(String, String, String, GroupStats)> = Vec::new();
        for ((ver, plat, src), rs) in by {
            let st = GroupStats::of(&rs);
            groups.push(st.to_json(&ver, &plat, &src));
            stats.push((ver, plat, src, st));
        }
        v.push("groups", groups);
        let regs = regressions(&stats);
        v.push(
            "alerts",
            alerts(
                &rows,
                &regs,
                self.dropped.load(Ordering::Relaxed),
                day_now(),
            ),
        );
        v.push("regressions", regs);
        v.push("shadow_read_ahead", shadow_table(&rows));
        let missed = lock(&self.prefetch).sweep(Instant::now());
        self.write_prefetch(missed);
        v.push(
            "shadow_prefetch",
            self.read()
                .map(|c| prefetch_table(&c))
                .unwrap_or_else(Value::obj),
        );
        v
    }

    /// One profile's viewing: per title, time watched and what happened; with `title`, also
    /// a 50-step heatmap of how often each part was watched. Only opted-in profiles have any.
    pub fn viewing(&self, profile: &str, title: Option<&str>) -> Value {
        let mut v = Value::obj();
        v.push("profile", profile);
        v.push(
            "collecting",
            self.settings()
                .viewing_profiles
                .iter()
                .any(|p| p == profile),
        );
        let Some(c) = self.read() else {
            v.push("titles", Vec::<Value>::new());
            return v;
        };
        let titles: Vec<(String, i64, i64)> = c
            .prepare(
                "SELECT title, SUM(end_ms - start_ms), MAX(dur_ms) FROM intervals
                 WHERE profile = ?1 GROUP BY title ORDER BY MAX(day) DESC LIMIT 200",
            )
            .and_then(|mut st| {
                st.query_map([profile], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect()
            })
            .unwrap_or_default();
        let counts: HashMap<(String, String), i64> = c
            .prepare(
                "SELECT title, kind, COUNT(*) FROM view_events WHERE profile = ?1
                 GROUP BY title, kind",
            )
            .and_then(|mut st| {
                st.query_map([profile], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
                    .collect()
            })
            .unwrap_or_default();
        let mut seen = HashSet::new();
        let mut list = Vec::new();
        let mut row = |t: &str, watched: i64, dur: i64| {
            let mut o = Value::obj();
            o.push("title", t);
            o.push("watched_ms", watched);
            o.push("duration_ms", dur);
            for k in [
                "pause",
                "seek_forward",
                "rewind",
                "resume",
                "abandon",
                "complete",
            ] {
                o.push(
                    k,
                    counts
                        .get(&(t.to_string(), k.to_string()))
                        .copied()
                        .unwrap_or(0),
                );
            }
            list.push(o);
        };
        for (t, w, d) in &titles {
            seen.insert(t.clone());
            row(t, *w, *d);
        }
        // Titles with events but no interval yet (completed straight away, say).
        let extra: HashSet<&String> = counts.keys().map(|(t, _)| t).collect();
        for t in extra {
            if !seen.contains(t) {
                row(t, 0, 0);
            }
        }
        v.push("titles", list);
        v.push("choices", choices(&c, profile));
        v.push("browsing", browsing(&c, profile));
        if let Some(t) = title {
            v.push("heatmap", heatmap(&c, profile, t));
        }
        v
    }
}

/// Sound and subtitle choices: per kind and value, how often the viewer picked it and how
/// often the player did.
fn choices(c: &Connection, profile: &str) -> Value {
    let rows: Vec<(String, String, i64, i64)> = c
        .prepare(
            "SELECT kind, value, SUM(flag), SUM(1 - flag) FROM prefs
             WHERE profile = ?1 AND kind IN ('audio', 'subtitle')
             GROUP BY kind, value ORDER BY COUNT(*) DESC LIMIT 50",
        )
        .and_then(|mut st| {
            st.query_map([profile], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect()
        })
        .unwrap_or_default();
    Value::Arr(
        rows.into_iter()
            .map(|(k, val, picked, auto)| {
                let mut o = Value::obj();
                o.push("kind", k);
                o.push("value", val);
                o.push("picked", picked);
                o.push("auto", auto);
                o
            })
            .collect(),
    )
}

/// Browsing counts: pages opened, searches made, searches that found nothing, and titles
/// whose page was opened but that were never played.
fn browsing(c: &Connection, profile: &str) -> Value {
    let one = |sql: &str| -> i64 {
        c.query_row(sql, [profile], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten()
            .unwrap_or(0)
    };
    let mut o = Value::obj();
    o.push(
        "pages",
        one("SELECT COUNT(*) FROM prefs WHERE profile = ?1 AND kind = 'page'"),
    );
    o.push(
        "searches",
        one("SELECT COUNT(*) FROM prefs WHERE profile = ?1 AND kind = 'search'"),
    );
    o.push(
        "empty_searches",
        one("SELECT COUNT(*) FROM prefs WHERE profile = ?1 AND kind = 'search' AND flag = 0"),
    );
    o.push(
        "opened_not_played",
        one(
            "SELECT COUNT(DISTINCT title) FROM prefs WHERE profile = ?1 AND kind = 'page'
             AND title NOT IN (SELECT title FROM intervals WHERE profile = ?1)
             AND title NOT IN (SELECT title FROM view_events WHERE profile = ?1)",
        ),
    );
    o
}

/// How many times each fiftieth of the film was watched (whole passes, by overlap).
fn heatmap(c: &Connection, profile: &str, title: &str) -> Value {
    const STEPS: usize = 50;
    let spans: Vec<(i64, i64, i64)> = c
        .prepare("SELECT start_ms, end_ms, dur_ms FROM intervals WHERE profile = ?1 AND title = ?2")
        .and_then(|mut st| {
            st.query_map(params![profile, title], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect()
        })
        .unwrap_or_default();
    let dur = spans.iter().map(|s| s.2.max(s.1)).max().unwrap_or(0);
    if dur <= 0 {
        return Value::Arr(Vec::new());
    }
    let step = dur as f64 / STEPS as f64;
    let mut cells = vec![0f64; STEPS];
    for (a, b, _) in spans {
        for (i, cell) in cells.iter_mut().enumerate() {
            let lo = i as f64 * step;
            let hi = lo + step;
            let overlap = (b as f64).min(hi) - (a as f64).max(lo);
            if overlap > 0.0 {
                *cell += overlap / step;
            }
        }
    }
    Value::Arr(
        cells
            .into_iter()
            .map(|c| Value::Num((c * 100.0).round() / 100.0))
            .collect(),
    )
}

fn pct(sorted: &[i64], p: usize) -> i64 {
    let i = ((sorted.len() - 1) * p + 50) / 100;
    sorted[i.min(sorted.len() - 1)]
}

fn writer(conn: Connection, rx: Receiver<Job>, mut settings: Settings) {
    let mut pruned = Instant::now() - PRUNE_EVERY;
    loop {
        if pruned.elapsed() >= PRUNE_EVERY {
            prune(&conn, &settings);
            pruned = Instant::now();
        }
        let first = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(j) => j,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Whatever else is waiting goes in the same transaction.
        let mut jobs = vec![first];
        while jobs.len() < 256 {
            match rx.try_recv() {
                Ok(j) => jobs.push(j),
                Err(_) => break,
            }
        }
        let mut syncs = Vec::new();
        let tx = conn.unchecked_transaction();
        for j in jobs {
            let r = match j {
                Job::Attempt(day, a) => conn.execute(
                    "INSERT INTO attempts VALUES
                     (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
                    params![
                        day,
                        a.platform,
                        a.app_version,
                        a.source,
                        a.outcome,
                        a.cause,
                        a.startup_ms,
                        a.stalls,
                        a.stall_ms,
                        a.seeks,
                        a.errors,
                        a.reconnects,
                        a.seek_ms,
                        a.played_ms,
                        a.open_ms,
                        a.warmth,
                        a.shadow_read_ahead
                    ],
                ),
                Job::Interval {
                    day,
                    profile,
                    title,
                    start_ms,
                    end_ms,
                    dur_ms,
                } => conn.execute(
                    "INSERT INTO intervals VALUES (?1,?2,?3,?4,?5,?6)",
                    params![day, profile, title, start_ms, end_ms, dur_ms],
                ),
                Job::Event {
                    day,
                    profile,
                    title,
                    ev,
                } => conn.execute(
                    "INSERT INTO view_events VALUES (?1,?2,?3,?4,?5,?6)",
                    params![day, profile, title, ev.kind, ev.pos_ms, ev.to_ms],
                ),
                Job::Pref {
                    day,
                    profile,
                    kind,
                    title,
                    value,
                    flag,
                } => conn.execute(
                    "INSERT INTO prefs VALUES (?1,?2,?3,?4,?5,?6)",
                    params![day, profile, kind, title, value, flag],
                ),
                Job::Shadow {
                    day,
                    event,
                    lead_ms,
                } => conn.execute(
                    "INSERT INTO shadow_prefetch VALUES (?1,?2,?3)",
                    params![day, event, lead_ms],
                ),
                Job::Delete {
                    diagnostics,
                    viewing,
                    profile,
                } => {
                    let mut r = Ok(0);
                    if diagnostics {
                        r = conn
                            .execute("DELETE FROM attempts", [])
                            .and_then(|_| conn.execute("DELETE FROM shadow_prefetch", []));
                    }
                    if viewing {
                        for t in VIEWING_TABLES {
                            r = r.and_then(|_| match &profile {
                                Some(p) => conn
                                    .execute(&format!("DELETE FROM {t} WHERE profile = ?1"), [p]),
                                None => conn.execute(&format!("DELETE FROM {t}"), []),
                            });
                        }
                    }
                    r
                }
                Job::Prune(s) => {
                    settings = s;
                    prune(&conn, &settings);
                    Ok(0)
                }
                Job::Sync(done) => {
                    syncs.push(done);
                    Ok(0)
                }
            };
            if let Err(e) = r {
                eprintln!("core-engine: telemetry write: {e}");
            }
        }
        if let Ok(tx) = tx {
            let _ = tx.commit();
        }
        for s in syncs {
            let _ = s.try_send(());
        }
    }
}

/// Everything kept about what a profile watched, chose and browsed.
const VIEWING_TABLES: [&str; 3] = ["intervals", "view_events", "prefs"];

fn prune(conn: &Connection, s: &Settings) {
    let today = day_now();
    let d = today - i64::from(s.keep_diagnostics_days);
    let v = today - i64::from(s.keep_viewing_days);
    let _ = conn.execute("DELETE FROM attempts WHERE day < ?1", [d]);
    let _ = conn.execute("DELETE FROM shadow_prefetch WHERE day < ?1", [d]);
    for t in VIEWING_TABLES {
        let _ = conn.execute(&format!("DELETE FROM {t} WHERE day < ?1"), [v]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(o: &Observed) -> Vec<&'static str> {
        o.events.iter().map(|e| e.2.kind).collect()
    }

    #[test]
    fn progress_reports_become_intervals_and_events() {
        let mut v = Viewing::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut r = |s, pos, ended| v.report(at(s), "p1", "s1", "film", pos, 6_000_000, ended);
        assert_eq!(r(0, 0, false), Observed::default());
        // Ten seconds of watching, then a paused stretch.
        assert!(r(10, 10_000, false).events.is_empty());
        assert_eq!(kinds(&r(30, 10_000, false)), ["pause"]);
        assert!(r(40, 20_000, false).events.is_empty());
        // A jump ahead closes the interval [0, 20 s].
        let o = r(42, 600_000, false);
        assert_eq!(kinds(&o), ["seek_forward"]);
        assert_eq!(o.intervals[0].2..o.intervals[0].3, 0..20_000);
        // Back a little: a rewind.
        let o = r(52, 590_000, false);
        assert_eq!(kinds(&o), ["rewind"]);
        // Nothing was watched between the jump and the rewind: no interval.
        assert!(o.intervals.is_empty());
        let o = r(62, 600_000, true);
        assert_eq!(kinds(&o), ["complete"]);
        assert_eq!(o.intervals[0].2..o.intervals[0].3, 590_000..600_000);
    }

    #[test]
    fn a_quiet_session_is_abandoned_and_picking_it_up_is_a_resume() {
        let mut v = Viewing::default();
        let t0 = Instant::now();
        v.report(t0, "p1", "a", "film", 100_000, 6_000_000, false);
        v.report(
            t0 + Duration::from_secs(10),
            "p1",
            "a",
            "film",
            110_000,
            6_000_000,
            false,
        );
        let o = v.sweep(t0 + IDLE + Duration::from_secs(11));
        assert_eq!(kinds(&o), ["abandon"]);
        assert_eq!(o.intervals.len(), 1);
        let o = v.report(t0 + IDLE * 2, "p1", "b", "film", 107_000, 6_000_000, false);
        assert_eq!(kinds(&o), ["resume"]);
        // Another profile's stop is not this profile's resume.
        let o = v.report(t0 + IDLE * 2, "p2", "c", "film", 110_000, 6_000_000, false);
        assert!(o.events.is_empty());
    }

    #[test]
    fn tracks_stay_bounded() {
        let mut v = Viewing::default();
        let t0 = Instant::now();
        for i in 0..(MAX_TRACKS as u64 + 5) {
            v.report(
                t0 + Duration::from_millis(i),
                "p",
                &format!("s{i}"),
                "f",
                5_000,
                0,
                false,
            );
        }
        assert_eq!(v.tracks.len(), MAX_TRACKS);
    }

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "core-engine-telemetry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn viewing_is_kept_only_for_opted_in_profiles_and_deletes_at_once() {
        let d = dir();
        let t = Telemetry::open(&d);
        assert!(t.enabled());
        t.progress("p1", "s", "film", 0, 600_000, false);
        t.progress("p1", "s", "film", 60_000, 600_000, true);
        t.flush();
        assert!(t
            .viewing("p1", None)
            .get("titles")
            .unwrap()
            .arr()
            .is_empty());

        let on = json::parse(r#"{"profile":"p1","viewing":true}"#).unwrap();
        assert_eq!(t.update(&on).unwrap().viewing_profiles, ["p1"]);
        let t0 = Instant::now();
        for i in 0..=60 {
            let s = t0 + Duration::from_secs(i * 10);
            t.progress_at(s, "p1", "s2", "film", i as i64 * 10_000, 600_000, i == 60);
        }
        // Straight to the end: a seek and a completion, not ten minutes watched.
        t.progress_at(t0, "p1", "s9", "other", 0, 600_000, false);
        t.progress_at(
            t0 + Duration::from_secs(1),
            "p1",
            "s9",
            "other",
            600_000,
            600_000,
            true,
        );
        t.progress("p2", "s3", "film", 0, 600_000, false);
        t.flush();
        let v = t.viewing("p1", Some("film"));
        let titles = v.get("titles").unwrap().arr();
        let other = titles.iter().find(|r| r.s("title") == "other").unwrap();
        assert_eq!(
            (
                other.n("watched_ms"),
                other.n("seek_forward"),
                other.n("complete")
            ),
            (0.0, 1.0, 1.0)
        );
        let row = titles.iter().find(|r| r.s("title") == "film").unwrap();
        assert_eq!((row.n("watched_ms"), row.n("complete")), (600_000.0, 1.0));
        let heat = v.get("heatmap").unwrap().arr();
        assert_eq!(heat.len(), 50);
        assert!(heat.iter().all(|c| c.num() == Some(1.0)), "{heat:?}");
        assert!(t
            .viewing("p2", None)
            .get("titles")
            .unwrap()
            .arr()
            .is_empty());

        // Settings survive a restart.
        drop(t);
        let t = Telemetry::open(&d);
        assert_eq!(t.settings().viewing_profiles, ["p1"]);
        t.delete(false, true, Some("p1"));
        assert!(t
            .viewing("p1", None)
            .get("titles")
            .unwrap()
            .arr()
            .is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn choices_and_browsing_are_opt_in_never_keep_search_text_and_delete() {
        let d = dir();
        let t = Telemetry::open(&d);
        t.choice("p1", "film", "audio", "eng|aac", true);
        t.browse("p1", "search", "secret words", false);
        t.flush();
        let v = t.viewing("p1", None);
        assert!(v.get("choices").unwrap().arr().is_empty());
        assert_eq!(v.get("browsing").unwrap().n("searches"), 0.0);

        let on = json::parse(r#"{"profile":"p1","viewing":true}"#).unwrap();
        t.update(&on).unwrap();
        t.choice("p1", "film", "audio", "eng|aac", true);
        t.choice("p1", "film2", "audio", "eng|aac", false);
        t.choice("p1", "film", "subtitle", "off", true);
        t.choice("p1", "film", "video", "x", true);
        t.browse("p1", "search", "secret words", false);
        t.browse("p1", "search", "", true);
        t.browse("p1", "page", "film", true);
        t.browse("p1", "page", "never-played", true);
        t.progress("p1", "s", "film", 0, 600_000, false);
        t.progress("p1", "s", "film", 10_000, 600_000, false);
        t.choice("p2", "film", "audio", "eng|aac", true);
        t.flush();
        let v = t.viewing("p1", None);
        let ch = v.get("choices").unwrap().arr();
        let eng = ch.iter().find(|c| c.s("value") == "eng|aac").unwrap();
        assert_eq!(
            (eng.s("kind"), eng.n("picked"), eng.n("auto")),
            ("audio", 1.0, 1.0)
        );
        assert_eq!(ch.len(), 2, "{ch:?}");
        let b = v.get("browsing").unwrap();
        assert_eq!(
            (
                b.n("pages"),
                b.n("searches"),
                b.n("empty_searches"),
                b.n("opened_not_played")
            ),
            (2.0, 2.0, 1.0, 1.0)
        );
        let db = std::fs::read(d.join("telemetry.db")).unwrap();
        assert!(!db.windows(6).any(|w| w == b"secret"));

        t.delete(false, true, Some("p1"));
        let v = t.viewing("p1", None);
        assert!(v.get("choices").unwrap().arr().is_empty());
        assert_eq!(v.get("browsing").unwrap().n("pages"), 0.0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_prefetch_rule_is_scored_against_a_synthetic_binge_without_titles() {
        let d = dir();
        let t = Telemetry::open(&d);
        let t0 = Instant::now();
        let next = |id: &str| -> Option<String> {
            let n: u32 = id.strip_prefix("show-e")?.parse().ok()?;
            (n < 4).then(|| format!("show-e{}", n + 1))
        };
        // Four episodes back to back, then one started cold: three hits, one miss
        // (episode four, the last, has no next), three continuations.
        for ep in 1..=4u64 {
            let id = format!("show-e{ep}");
            let base = t0 + Duration::from_secs((ep - 1) * 1600);
            for (s, pos) in [(0, 0), (1300, 1_300_000), (1420, 1_420_000)] {
                t.prefetch_at(
                    base + Duration::from_secs(s),
                    "p1",
                    &id,
                    pos,
                    1_500_000,
                    || next(&id),
                );
            }
        }
        t.prefetch_at(t0, "p2", "show-e1", 1_450_000, 1_500_000, || {
            next("show-e1")
        });
        let later = t0 + crate::shadow::WINDOW * 2;
        let missed = lock(&t.prefetch).sweep(later);
        t.write_prefetch(missed);
        t.flush();
        let h = t.health();
        let p = h.get("shadow_prefetch").unwrap();
        assert_eq!(
            (p.n("predicted"), p.n("hit"), p.n("miss"), p.n("continued")),
            (4.0, 3.0, 1.0, 3.0),
            "{}",
            p.to_json()
        );
        assert_eq!((p.n("precision"), p.n("recall")), (0.75, 1.0));
        assert_eq!(p.n("lead_ms_p50"), 180_000.0);
        let db = std::fs::read(d.join("telemetry.db")).unwrap();
        assert!(!db.windows(6).any(|w| w == b"show-e"));
        t.delete(true, false, None);
        assert_eq!(
            t.health().get("shadow_prefetch").unwrap().n("predicted"),
            0.0
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_newer_version_is_flagged_only_with_enough_data() {
        let d = dir();
        let t = Telemetry::open(&d);
        let row = |ver: &str, ms: i64, outcome: &str| AttemptRow {
            platform: "tv".into(),
            app_version: ver.into(),
            source: "local_core".into(),
            outcome: outcome.into(),
            startup_ms: (outcome != "failed_start").then_some(ms),
            played_ms: Some(100_000),
            stall_ms: 1_000,
            ..Default::default()
        };
        for _ in 0..25 {
            t.attempt(row("1.9", 1000, "closed"));
            t.attempt(row("1.10", 2000, "closed"));
        }
        for _ in 0..5 {
            t.attempt(row("1.10", 0, "failed_start"));
            t.attempt(row("2.0-beta", 500, "closed"));
        }
        t.flush();
        let h = t.health();
        let regs = h.get("regressions").unwrap().arr();
        // 2.0-beta is newest but has only five plays.
        assert_eq!(regs[0].s("verdict"), "not_enough_data", "{}", h.to_json());
        assert_eq!(regs[0].s("version"), "2.0-beta");
        let g = h
            .get("groups")
            .unwrap()
            .arr()
            .iter()
            .find(|g| g.s("app_version") == "1.9")
            .cloned()
            .unwrap();
        assert_eq!(
            g.n("rebuffer_ratio"),
            (1000.0f64 / 101_000.0 * 10_000.0).round() / 10_000.0
        );
        // Without the beta, 1.10 against 1.9: slower and failing more.
        let mut stats: Vec<_> = ["1.9", "1.10"]
            .iter()
            .map(|v| {
                let rows = health_rows(&t.read().unwrap());
                let rs: Vec<&HealthRow> = rows.iter().filter(|r| r.version == *v).collect();
                (
                    v.to_string(),
                    "tv".to_string(),
                    "local_core".to_string(),
                    GroupStats::of(&rs),
                )
            })
            .collect();
        let r = regressions(&stats);
        let r = &r.arr()[0];
        assert_eq!(
            (r.s("version"), r.s("verdict")),
            ("1.10", "worse"),
            "{}",
            r.to_json()
        );
        assert_eq!(r.get("findings").unwrap().arr().len(), 2);
        stats.truncate(1);
        assert!(regressions(&stats).arr().is_empty());
        assert!(version_key("1.10") > version_key("1.9"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_shadow_rule_is_tabled_against_real_stalls() {
        let d = dir();
        let t = Telemetry::open(&d);
        for (shadow, stalls) in [("raise", 2), ("raise", 0), ("keep", 0)] {
            t.attempt(AttemptRow {
                outcome: "closed".into(),
                shadow_read_ahead: shadow.into(),
                stalls,
                ..Default::default()
            });
        }
        t.flush();
        let s = t.health().get("shadow_read_ahead").cloned().unwrap();
        let raise = s.get("raise").unwrap();
        assert_eq!((raise.n("attempts"), raise.n("stalled")), (2.0, 1.0));
        assert_eq!(s.get("keep").unwrap().n("stalled"), 0.0);
        assert!(s.get("hold").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn alerts_need_enough_recent_failures() {
        let row = |day, outcome: &str| HealthRow {
            day,
            version: "1".into(),
            platform: "tv".into(),
            source: "local_core".into(),
            outcome: outcome.into(),
            startup_ms: None,
            stall_ms: 0,
            stalls: 0,
            seek_ms: None,
            played_ms: None,
            open_ms: None,
            shadow: String::new(),
        };
        let today = 20_000;
        let mut rows: Vec<HealthRow> = (0..8).map(|_| row(today, "closed")).collect();
        rows.extend((0..2).map(|_| row(today, "failed_start")));
        let a = alerts(&rows, &Value::Arr(vec![]), 0, today);
        assert_eq!(a.arr().len(), 1, "{}", a.to_json());
        assert!(a.arr()[0].s("message").starts_with("2 of 10 plays on tv"));
        // Old failures and too few plays say nothing.
        let old: Vec<HealthRow> = (0..10).map(|_| row(today - 5, "failed_start")).collect();
        assert!(alerts(&old, &Value::Arr(vec![]), 0, today).arr().is_empty());
        let few: Vec<HealthRow> = (0..5).map(|_| row(today, "failed_start")).collect();
        assert!(alerts(&few, &Value::Arr(vec![]), 0, today).arr().is_empty());
        assert_eq!(alerts(&[], &Value::Arr(vec![]), 3, today).arr().len(), 1);
    }

    #[test]
    fn health_groups_attempts_and_can_be_turned_off() {
        let d = dir();
        let t = Telemetry::open(&d);
        for (ms, outcome) in [(800, "closed"), (1200, "ended"), (3000, "closed")] {
            t.attempt(AttemptRow {
                platform: "tv".into(),
                app_version: "1.0".into(),
                source: "local_core".into(),
                outcome: outcome.into(),
                startup_ms: Some(ms),
                ..Default::default()
            });
        }
        t.attempt(AttemptRow {
            platform: "tv".into(),
            app_version: "1.0".into(),
            source: "local_core".into(),
            outcome: "failed_start".into(),
            cause: "unknown".into(),
            ..Default::default()
        });
        t.flush();
        let h = t.health();
        let g = &h.get("groups").unwrap().arr()[0];
        assert_eq!(g.n("attempts"), 4.0);
        assert_eq!(g.get("outcomes").unwrap().n("failed_start"), 1.0);
        assert_eq!(
            (g.n("startup_p50_ms"), g.n("startup_p90_ms")),
            (1200.0, 3000.0)
        );

        let off = json::parse(r#"{"diagnostics":false}"#).unwrap();
        t.update(&off).unwrap();
        t.attempt(AttemptRow::default());
        t.flush();
        assert_eq!(
            t.health().get("groups").unwrap().arr()[0].n("attempts"),
            4.0
        );
        t.delete(true, false, None);
        assert!(t.health().get("groups").unwrap().arr().is_empty());
        let bad = json::parse(r#"{"keep_viewing_days":0}"#).unwrap();
        assert!(t.update(&bad).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
