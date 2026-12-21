//! Background SQLite writer, schema migration, batching, deletion, and retention pruning.

use super::{day_now, lock, AttemptRow, Settings, ViewEvent, ATTEMPT_COLUMNS, PRUNE_EVERY};
use crate::json::JsonExt;
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) enum Job {
    Diagnostic(crate::diag::Snapshot),
    Link(String, Option<String>),
    Attempt(i64, Box<AttemptRow>),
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
    Delete {
        diagnostics: bool,
        viewing: bool,
        profile: Option<String>,
        done: SyncSender<Result<(), String>>,
    },
    Prune(Settings),
    Sync(SyncSender<()>),
}

/// Where one playing session stands, to tell watching from seeking.

#[derive(Default)]
pub(super) struct WriteErrors {
    pub(super) rows: AtomicU64,
    pub(super) last: Mutex<String>,
}

impl WriteErrors {
    fn note(&self, rows: u64, e: &dyn std::fmt::Display) {
        if rows > 0 {
            self.rows.fetch_add(rows, Ordering::Relaxed);
        }
        *lock(&self.last) = e.to_string();
        eprintln!("core-engine: telemetry write: {e}");
    }
}

pub(super) fn migrate(c: &Connection) -> rusqlite::Result<()> {
    let have: HashSet<String> = c
        .prepare("SELECT name FROM pragma_table_info('attempts')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for (col, ty) in ATTEMPT_COLUMNS {
        if !have.contains(*col) {
            c.execute_batch(&format!("ALTER TABLE attempts ADD COLUMN {col} {ty}"))?;
        }
    }
    // Rows from before attempts had ids keep NULL, which never conflicts.
    c.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS attempts_id ON attempts(attempt)")
}

/// Every `attempts` column a row sets, in `AttemptRow` order.
const ATTEMPT_INSERT: &str = "INSERT INTO attempts(day, attempt, final_report, engine_version,
  engine_build, platform, app_version, source, outcome, cause, startup_ms, stalls, stall_ms,
  seeks, errors, reconnects, seek_ms, played_ms, open_ms, warmth,
  network_rate, network_trouble, buffer_ahead_ms, frames_shown, frames_dropped, video_decoder,
  audio_path, upstream_first_byte_ms, upstream_timeouts, upstream_fallbacks, upstream_reconnects)
 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,
  ?25,?26,?27,?28,?29,?30,?31)
 ON CONFLICT(attempt) DO UPDATE SET final_report = excluded.final_report,
  engine_version = excluded.engine_version, engine_build = excluded.engine_build,
  platform = excluded.platform, app_version = excluded.app_version, source = excluded.source,
  outcome = excluded.outcome, cause = excluded.cause, startup_ms = excluded.startup_ms,
  stalls = excluded.stalls, stall_ms = excluded.stall_ms, seeks = excluded.seeks,
  errors = excluded.errors, reconnects = excluded.reconnects, seek_ms = excluded.seek_ms,
  played_ms = excluded.played_ms, open_ms = excluded.open_ms, warmth = excluded.warmth,
  network_rate = excluded.network_rate,
  network_trouble = excluded.network_trouble, buffer_ahead_ms = excluded.buffer_ahead_ms,
  frames_shown = excluded.frames_shown, frames_dropped = excluded.frames_dropped,
  video_decoder = excluded.video_decoder, audio_path = excluded.audio_path,
  upstream_first_byte_ms = excluded.upstream_first_byte_ms,
  upstream_timeouts = excluded.upstream_timeouts,
  upstream_fallbacks = excluded.upstream_fallbacks,
  upstream_reconnects = excluded.upstream_reconnects
 WHERE attempts.final_report IS NOT 1 OR excluded.final_report = 1";

fn opt(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

fn insert_attempt(c: &Connection, day: i64, a: &AttemptRow) -> rusqlite::Result<usize> {
    c.execute(
        ATTEMPT_INSERT,
        params![
            day,
            opt(&a.attempt),
            a.final_report,
            opt(&a.engine_version),
            opt(&a.engine_build),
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
            a.network_rate,
            a.network_trouble,
            a.buffer_ahead_ms,
            a.frames_shown,
            a.frames_dropped,
            opt(&a.video_decoder),
            opt(&a.audio_path),
            a.upstream_first_byte_ms,
            a.upstream_timeouts,
            a.upstream_fallbacks,
            a.upstream_reconnects,
        ],
    )
}

/// How long a deletion waits for room in the queue, and then for the database.
pub(super) const DELETE_QUEUE_WAIT: Duration = Duration::from_secs(5);
pub(super) const DELETE_WAIT: Duration = Duration::from_secs(30);

pub(super) fn writer(
    conn: Connection,
    rx: Receiver<Job>,
    mut settings: Settings,
    errs: &WriteErrors,
) {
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
        let mut batch = Batch::begin(&conn);
        for j in jobs {
            let r = match j {
                Job::Diagnostic(row) => conn.execute(
                    "INSERT INTO diagnostics(id,saved,owner,data) VALUES (?1,?2,?3,?4)
                     ON CONFLICT(id) DO UPDATE SET saved=excluded.saved,owner=excluded.owner,data=excluded.data",
                    params![row.id, row.saved, row.owner, row.data.to_json()],
                ),
                Job::Link(id, owner) => conn.execute(
                    "UPDATE diagnostics SET owner=?2 WHERE id=?1",
                    params![id, owner],
                ),
                Job::Attempt(day, a) => insert_attempt(&conn, day, &a),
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
                Job::Delete {
                    diagnostics,
                    viewing,
                    profile,
                    done,
                } => {
                    // What came before is saved first, so the deletion covers it, and the
                    // deletion is its own transaction, so its answer is the truth.
                    batch.commit(errs);
                    let r = delete(&conn, diagnostics, viewing, profile.as_deref());
                    if let Err(e) = &r {
                        errs.note(0, e);
                    }
                    let _ = done.try_send(r.map_err(|e| e.to_string()));
                    batch = Batch::begin(&conn);
                    continue;
                }
                Job::Prune(s) => {
                    settings = s;
                    prune(&conn, &settings);
                    continue;
                }
                Job::Sync(done) => {
                    syncs.push(done);
                    continue;
                }
            };
            match r {
                Ok(_) => batch.rows += 1,
                Err(e) => errs.note(1, &e),
            }
        }
        batch.commit(errs);
        for s in syncs {
            let _ = s.try_send(());
        }
    }
}

/// Rows written in one transaction (or, if it couldn't begin, one by one).
struct Batch<'c> {
    conn: &'c Connection,
    open: bool,
    rows: u64,
}

impl<'c> Batch<'c> {
    fn begin(conn: &'c Connection) -> Batch<'c> {
        Batch {
            conn,
            open: conn.execute_batch("BEGIN").is_ok(),
            rows: 0,
        }
    }

    /// Commits; a failed commit loses the batch's rows, and says so.
    fn commit(&mut self, errs: &WriteErrors) {
        if std::mem::take(&mut self.open) {
            if let Err(e) = self.conn.execute_batch("COMMIT") {
                let _ = self.conn.execute_batch("ROLLBACK");
                errs.note(self.rows, &e);
            }
        }
        self.rows = 0;
    }
}

fn delete(
    conn: &Connection,
    diagnostics: bool,
    viewing: bool,
    profile: Option<&str>,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    if diagnostics {
        tx.execute("DELETE FROM diagnostics", [])?;
        tx.execute("DELETE FROM attempts", [])?;
    }
    if viewing {
        for t in VIEWING_TABLES {
            match profile {
                Some(p) => tx.execute(&format!("DELETE FROM {t} WHERE profile = ?1"), [p])?,
                None => tx.execute(&format!("DELETE FROM {t}"), [])?,
            };
        }
    }
    tx.commit()
}

/// Everything kept about what a profile watched, chose and browsed.
const VIEWING_TABLES: [&str; 3] = ["intervals", "view_events", "prefs"];

pub(super) fn diagnostic_cutoff(s: &Settings) -> i64 {
    crate::unix_now() - 86_400 * i64::from(s.keep_diagnostics_days.min(7))
}

fn prune(conn: &Connection, s: &Settings) {
    let _ = conn.execute(
        "DELETE FROM diagnostics WHERE saved < ?1",
        [diagnostic_cutoff(s)],
    );
    let today = day_now();
    let d = today - i64::from(s.keep_diagnostics_days);
    let v = today - i64::from(s.keep_viewing_days);
    let _ = conn.execute("DELETE FROM attempts WHERE day < ?1", [d]);
    for t in VIEWING_TABLES {
        let _ = conn.execute(&format!("DELETE FROM {t} WHERE day < ?1"), [v]);
    }
}
