//! Local telemetry: playback health over weeks, and (only for profiles that opt in) how films
//! are watched. Everything stays in `<state>/v2/telemetry.db`; nothing is sent anywhere.
//!
//! - **Playback health** (on unless turned off): one row per finished attempt from the apps'
//!   diagnostics: day, platform, app and engine version, source (local, cloud, HTTP), outcome,
//!   cause, timings and the player's last network, buffer, frame and decoder figures (unknown
//!   stays empty, never 0). An attempt that stopped reporting without a final report is kept as
//!   `unfinished`; a late final report replaces that row rather than adding one. No title, path
//!   or device id.
//! - **Detailed diagnostics**: separate engine and client snapshots for up to seven days.
//!   Kept under the playback health switch, independently of viewing history.
//! - **Viewing** (off unless a profile opts in): watched intervals and pause, seek, rewind,
//!   resume, abandonment and completion, worked out from the progress reports the apps send
//!   anyway, keyed by profile and item id, dated by day only.
//!
//! Writes go through a bounded queue to one background thread: a full queue drops the row
//! (and counts it), so a slow disk never holds up a progress report or playback. Rows the
//! database refused are counted too, with the last error. Old rows go after `keep_*_days`;
//! deleting waits for the database and says whether it worked.

use crate::json::{self, Value};
use rusqlite::{params, Connection};
mod health;
mod viewing;
mod writer;

use health::{alerts, health_rows, regressions, GroupStats, HealthRow};
pub use health::{ALERT_MIN, COMPARE_MIN};
use viewing::{browsing, choices, heatmap};
pub use viewing::{Observed, ViewEvent, Viewing};
use writer::{
    diagnostic_cutoff, migrate, writer, Job, WriteErrors, DELETE_QUEUE_WAIT, DELETE_WAIT,
};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Rows waiting for the writer before new ones are dropped.
const QUEUE: usize = 1024;
/// Progress tracks kept at once (one per playing session).
pub(super) const MAX_TRACKS: usize = 64;
/// A session not heard from in this long has stopped.
pub(super) const IDLE: Duration = Duration::from_secs(15 * 60);
/// How often old rows are pruned.
pub(super) const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);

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
    /// The app's attempt id: one row each, so a late final report replaces an `unfinished` one.
    pub attempt: String,
    /// False: the app stopped reporting before it said how the attempt ended (`unfinished`).
    pub final_report: bool,
    /// This engine's release version, and its build stamp (`engine_build`) to tell local
    /// builds of one version apart.
    pub engine_version: String,
    pub engine_build: String,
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
    /// The player's figures at its last report; none when it didn't send them.
    /// Network rate in bytes a second, and how often the network was in trouble.
    pub network_rate: Option<i64>,
    pub network_trouble: Option<i64>,
    pub buffer_ahead_ms: Option<i64>,
    pub frames_shown: Option<i64>,
    pub frames_dropped: Option<i64>,
    pub video_decoder: String,
    pub audio_path: String,
    /// The engine's side of cloud films read through its disk cache, over the attempt's
    /// connections; none when unknown (local films, direct links, no engine connection).
    /// Mean wait for the origin's headers, its silences cut off, open-ended requests given up
    /// for bounded ranges, and the engine's reconnects to the origin (not the app's own
    /// reconnects to the engine, which are `reconnects`).
    pub upstream_first_byte_ms: Option<i64>,
    pub upstream_timeouts: Option<i64>,
    pub upstream_fallbacks: Option<i64>,
    pub upstream_reconnects: Option<i64>,
}

/// A stamp of the running engine binary (its modified time, unix seconds): `crate::VERSION`
/// is the release's, and local builds of one version share it.
pub fn engine_build() -> &'static str {
    static STAMP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    STAMP.get_or_init(|| {
        std::env::current_exe()
            .and_then(std::fs::metadata)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(String::new(), |d| d.as_secs().to_string())
    })
}

pub struct Telemetry {
    path: Option<PathBuf>,
    settings_path: Option<PathBuf>,
    settings: Mutex<Settings>,
    tx: Option<SyncSender<Job>>,
    viewing: Mutex<Viewing>,
    dropped: Arc<AtomicU64>,
    writes: Arc<WriteErrors>,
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
            dropped: Arc::default(),
            writes: Arc::default(),
        }
    }
}

pub(super) fn day_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64 / 86_400)
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS diagnostics(
  id TEXT PRIMARY KEY, saved INTEGER NOT NULL, owner TEXT, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS diagnostics_saved ON diagnostics(saved);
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
DROP TABLE IF EXISTS shadow_prefetch;
CREATE INDEX IF NOT EXISTS prefs_p ON prefs(profile, kind);
CREATE INDEX IF NOT EXISTS attempts_day ON attempts(day);
CREATE INDEX IF NOT EXISTS intervals_pt ON intervals(profile, title);
CREATE INDEX IF NOT EXISTS events_pt ON view_events(profile, title);
";

/// Columns added to `attempts` after the first release: added in place, so older databases
/// keep their rows (with these empty).
pub(super) const ATTEMPT_COLUMNS: &[(&str, &str)] = &[
    ("attempt", "TEXT"),
    ("final_report", "INTEGER"),
    ("engine_version", "TEXT"),
    ("engine_build", "TEXT"),
    ("network_rate", "INTEGER"),
    ("network_trouble", "INTEGER"),
    ("buffer_ahead_ms", "INTEGER"),
    ("frames_shown", "INTEGER"),
    ("frames_dropped", "INTEGER"),
    ("video_decoder", "TEXT"),
    ("audio_path", "TEXT"),
    ("upstream_first_byte_ms", "INTEGER"),
    ("upstream_timeouts", "INTEGER"),
    ("upstream_fallbacks", "INTEGER"),
    ("upstream_reconnects", "INTEGER"),
];

impl Telemetry {
    /// Keep the path even if startup fails so deletion can distinguish an unavailable
    /// database from a server with no persistent state.
    pub fn open(v2_dir: &Path) -> Telemetry {
        let path = v2_dir.join("telemetry.db");
        let settings_path = v2_dir.join("telemetry.json");
        let settings = std::fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| json::parse(&s).ok())
            .map(|v| Settings::from_json(&v))
            .unwrap_or_default();
        let conn = match Connection::open(&path).and_then(|c| {
            c.busy_timeout(Duration::from_secs(5))?;
            c.execute_batch(SCHEMA)?;
            migrate(&c)?;
            let _: String = c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
            Ok(c)
        }) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("core-engine: telemetry off: {e}");
                return Telemetry {
                    path: Some(path),
                    ..Default::default()
                };
            }
        };
        let (tx, rx) = sync_channel(QUEUE);
        let first = settings.clone();
        let writes = Arc::<WriteErrors>::default();
        let w = writes.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-telemetry".into())
            .spawn(move || writer(conn, rx, first, &w));
        if spawned.is_err() {
            return Telemetry {
                path: Some(path),
                ..Default::default()
            };
        }
        Telemetry {
            path: Some(path),
            settings_path: Some(settings_path),
            settings: Mutex::new(settings),
            tx: Some(tx),
            viewing: Mutex::default(),
            dropped: Arc::default(),
            writes,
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

    /// Queues `job` even when the queue is full, waiting up to `DELETE_QUEUE_WAIT`: for an
    /// admin's request, never for playback.
    fn send_waiting(&self, mut job: Job) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Ok(());
        };
        let until = Instant::now() + DELETE_QUEUE_WAIT;
        loop {
            match tx.try_send(job) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    return Err("the telemetry writer has stopped".into())
                }
                Err(TrySendError::Full(j)) if Instant::now() < until => {
                    job = j;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TrySendError::Full(_)) => return Err("the telemetry queue is full".into()),
            }
        }
    }

    /// Waits (a little) for what was queued to be written: for tests.
    pub fn flush(&self) {
        if let Some(tx) = &self.tx {
            let (done, wait) = sync_channel(1);
            if tx.send(Job::Sync(done)).is_ok() {
                let _ = wait.recv_timeout(Duration::from_secs(5));
            }
        }
    }

    pub(crate) fn keeping_diagnostics(&self) -> bool {
        self.enabled() && lock(&self.settings).diagnostics
    }

    pub(crate) fn snapshot(&self, row: crate::diag::Snapshot) {
        if self.keeping_diagnostics() {
            self.send(Job::Diagnostic(row));
        }
    }

    // A report can arrive after the connection closed. Relink only existing rows, so
    // a late report cannot recreate a connection the owner already deleted.
    pub(crate) fn link(&self, id: String, owner: Option<String>) {
        if self.keeping_diagnostics() {
            self.send(Job::Link(id, owner));
        }
    }

    pub(crate) fn diagnostics(&self) -> Vec<crate::diag::Snapshot> {
        let Some(c) = self.read() else { return vec![] };
        let cutoff = diagnostic_cutoff(&lock(&self.settings));
        let mut result = Vec::new();
        for (prefix, limit) in [
            ("a:*", crate::diag::MAX_ATTEMPTS),
            ("e:*", crate::diag::MAX_ENGINE),
        ] {
            let rows = c
                .prepare(
                    "SELECT id,saved,owner,data FROM diagnostics WHERE saved >= ?1 AND id GLOB ?2
                 ORDER BY saved DESC,rowid DESC LIMIT ?3",
                )
                .and_then(|mut st| {
                    st.query_map(params![cutoff, prefix, limit], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()
                });
            match rows {
                Ok(rows) => {
                    for (id, saved, owner, raw) in rows {
                        if let Ok(data) = json::parse(&raw) {
                            result.push(crate::diag::Snapshot {
                                id,
                                saved,
                                owner,
                                data,
                            });
                        }
                    }
                }
                Err(e) => eprintln!("core-engine: reading diagnostics: {e}"),
            }
        }
        result
    }

    /// A finished attempt, for playback health.
    pub fn attempt(&self, row: AttemptRow) {
        if lock(&self.settings).diagnostics {
            self.send(Job::Attempt(day_now(), Box::new(row)));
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
        // The writer prunes by these settings later too, so this one must not be dropped.
        if let Err(e) = self.send_waiting(Job::Prune(s.clone())) {
            eprintln!("core-engine: telemetry settings: {e}");
        }
        Ok(s)
    }

    /// Deletes kept rows now: playback health, viewing (one profile's, or all), or both. Rows
    /// queued before it are deleted too. Err: the database didn't confirm the deletion.
    pub fn delete(
        &self,
        diagnostics: bool,
        viewing: bool,
        profile: Option<&str>,
    ) -> Result<(), String> {
        if viewing {
            let mut v = lock(&self.viewing);
            match profile {
                Some(p) => {
                    v.tracks.retain(|_, t| t.profile != p);
                    v.stopped.retain(|(pp, _), _| pp != p);
                }
                None => *v = Viewing::default(),
            }
        }
        if self.tx.is_none() {
            return if self.path.is_some() {
                Err("telemetry database unavailable".into())
            } else {
                Ok(())
            };
        }
        let (done, wait) = sync_channel(1);
        self.send_waiting(Job::Delete {
            diagnostics,
            viewing,
            profile: profile.map(str::to_string),
            done,
        })?;
        match wait.recv_timeout(DELETE_WAIT) {
            Ok(r) => r.map_err(|e| format!("couldn't delete telemetry: {e}")),
            Err(_) => Err("couldn't delete telemetry: the database didn't answer".into()),
        }
    }

    fn read(&self) -> Option<Connection> {
        self.tx.as_ref()?;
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
        let failed = self.writes.rows.load(Ordering::Relaxed);
        v.push("write_failures", failed as i64);
        let last = lock(&self.writes.last).clone();
        if !last.is_empty() {
            v.push("last_write_error", last);
        }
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
                failed,
                day_now(),
            ),
        );
        v.push("regressions", regs);
        v.push(
            "unfinished",
            rows.iter().filter(|r| r.outcome == "unfinished").count() as i64,
        );
        v
    }

    /// Playback health rows as kept, newest first: the last `days` days, at most `limit`
    /// rows (1-2000). Unknown figures are left out of a row rather than shown as 0.
    pub fn attempts(&self, days: u32, limit: u32) -> Value {
        let mut v = Value::obj();
        let Some(c) = self.read() else {
            v.push("attempts", Vec::<Value>::new());
            return v;
        };
        let since = day_now() - i64::from(days.clamp(1, 3650)) + 1;
        let rows: Vec<Value> = c
            .prepare(
                "SELECT * FROM attempts WHERE day >= ?1 ORDER BY day DESC, rowid DESC LIMIT ?2",
            )
            .and_then(|mut st| {
                let names: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
                st.query_map(params![since, limit.clamp(1, 2000)], |r| {
                    let mut o = Value::obj();
                    for (i, k) in names.iter().enumerate() {
                        match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Integer(n) if k == "final_report" => {
                                o.push(k, n != 0)
                            }
                            rusqlite::types::ValueRef::Integer(n) => o.push(k, n),
                            rusqlite::types::ValueRef::Real(n) => o.push(k, n),
                            rusqlite::types::ValueRef::Text(t) if !t.is_empty() => {
                                o.push(k, String::from_utf8_lossy(t).into_owned())
                            }
                            _ => {}
                        }
                    }
                    Ok(o)
                })?
                .collect()
            })
            .unwrap_or_default();
        v.push("attempts", rows);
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
    fn diagnostic_snapshots_survive_restart_and_follow_health_controls() {
        use crate::diag::Diag;
        let d = dir();
        {
            let t = Arc::new(Telemetry::open(&d));
            let diag = Arc::new(Diag::with_history(t.clone()));
            let tv = Some("fake-device".to_string());
            diag.engine_open(1, tv.clone(), "cloud_123456789abc?token=secret");
            diag.engine_closed(1, Ok(()));
            let body = json::parse(r#"{"attempt":"attempt-one","platform":"tv","report":{"path":"cloud_123456789abc","outcome":"closed","first_frame_ms":320}}"#).unwrap();
            diag.report(tv, &body).unwrap();
            diag.engine_open(2, None, "Movies/Private.mkv");
            diag.engine_progress(2, 3, 4);
            diag.checkpoint();
            drop(diag.http_request(None, "api/v1/stream/abcdef123456", 12, true));
            drop(diag.http_request(None, "api/v1/stream/abcdef123456", 13, true));
            t.flush();
            assert_eq!(diag.to_json().get("recent").unwrap().arr().len(), 1);
        }
        let t = Arc::new(Telemetry::open(&d));
        let diag = Diag::with_history(t.clone());
        let v = diag.to_json();
        let text = v.to_json();
        for private in ["secret", "fake-device", "Private.mkv"] {
            assert!(!text.contains(private));
        }
        assert!(v.get("live").unwrap().arr().is_empty());
        let a = &v.get("recent").unwrap().arr()[0];
        assert_eq!(a.get("client").unwrap().n("first_frame_ms"), 320.);
        assert_eq!(a.get("engine").unwrap().arr()[0].s("end"), "ok");
        let alone = v.get("engine_only").unwrap().arr();
        assert_eq!(alone.len(), 2);
        assert!(alone
            .iter()
            .any(|e| e.s("end") == "unfinished" && e.n("seeks") == 3.));
        assert!(alone
            .iter()
            .any(|e| e.n("requests") == 2. && e.n("bytes_asked") == 25.));
        diag.engine_open(2, None, "other");
        t.flush();
        assert_eq!(diag.to_json().get("engine_only").unwrap().arr().len(), 3);
        t.update(&json::parse(r#"{"diagnostics":false}"#).unwrap())
            .unwrap();
        t.delete(true, false, None).unwrap();
        diag.engine_closed(2, Ok(()));
        t.flush();
        assert!(t.diagnostics().is_empty());
        let _ = std::fs::remove_dir_all(d);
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
        t.update(&json::parse(r#"{"profile":"p2","viewing":true}"#).unwrap())
            .unwrap();
        t.browse("p2", "page", "film", true);
        t.delete(false, true, Some("p1")).unwrap();
        drop(t);
        let t = Telemetry::open(&d);
        assert_eq!(
            t.viewing("p2", None).get("browsing").unwrap().n("pages"),
            1.0
        );
        assert!(t
            .viewing("p1", None)
            .get("titles")
            .unwrap()
            .arr()
            .is_empty());
        let _ = std::fs::remove_dir_all(&d);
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
        t.delete(true, false, None).unwrap();
        assert!(t.health().get("groups").unwrap().arr().is_empty());
        let bad = json::parse(r#"{"keep_viewing_days":0}"#).unwrap();
        assert!(t.update(&bad).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
