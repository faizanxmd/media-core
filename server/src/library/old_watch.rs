//! Watch progress as the first server kept it, in `watch.json`. The library database holds it
//! now (`watch`); this reads the old files once to bring them in, and carries a profile's
//! progress in the old shape for the answers the apps read.
//!
//! An item is in exactly one of three states: not started (pos 0, not watched), part-way
//! (pos > 0, not watched) or finished (pos 0, watched). A rewatch is part-way again; `plays`
//! keeps the history. Progress ticks only mark the record dirty; it is written at most every
//! 15 s (and at once for a finish or a change by hand), through a temporary file and a rename,
//! so a reader never sees half a file.

use crate::json::{self, Value};
use crate::library::catalog::Catalog;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Progress ticks are saved at most this often.
pub const FLUSH_EVERY: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WState {
    /// Milliseconds; 0 when finished or never started.
    pub pos: i64,
    /// Milliseconds, as the player reported it.
    pub dur: i64,
    pub watched: bool,
    pub plays: i64,
    /// Last activity, unix seconds.
    pub at: f64,
}

impl WState {
    pub fn to_json(self) -> Value {
        let mut v = Value::obj();
        v.push("pos", self.pos);
        if self.dur != 0 {
            v.push("dur", self.dur);
        }
        v.push("watched", self.watched);
        if self.plays != 0 {
            v.push("plays", self.plays);
        }
        v.push("at", self.at);
        v
    }

    fn from_json(v: &Value) -> WState {
        WState {
            pos: v.n("pos") as i64,
            dur: v.n("dur") as i64,
            watched: v.get("watched").and_then(Value::bool).unwrap_or(false),
            plays: v.n("plays") as i64,
            at: v.n("at"),
        }
    }

    /// Started and not finished.
    pub fn part_way(&self) -> bool {
        self.pos > 0 && !self.watched
    }
}

/// Unix seconds, to the millisecond (as Go's `now()`).
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64 / 1000.0)
}

// Keep the two most recent client sequences in the same file as the position:
// enough for a retried finish after a restart or a rewatch on another device,
// without bloating watch.json on every flush.
const RECENT_SESSIONS: usize = 2;
struct Inner {
    sequences: BTreeMap<String, Vec<(String, i64)>>,
    m: BTreeMap<String, WState>,
    dirty: bool,
    disabled: bool,
    written: Instant,
}

pub struct Watch {
    /// Serialises disk flushes without holding `inner` across `fsync`.
    /// Lock ordering: always acquire `save_mu` before `inner`.
    save_mu: Mutex<()>,
    inner: Mutex<Inner>,
    path: Option<PathBuf>,
    /// The file was there but couldn't be read: never overwrite it.
    readonly: bool,
}

impl Watch {
    /// Progress kept in memory only (no state folder).
    pub fn memory() -> Watch {
        Watch {
            save_mu: Mutex::new(()),
            inner: Mutex::new(Inner {
                m: BTreeMap::new(),
                sequences: BTreeMap::new(),
                dirty: false,
                disabled: false,
                written: Instant::now(),
            }),
            path: None,
            readonly: false,
        }
    }

    /// Reads `watch.json` (missing: nothing watched yet).
    pub fn load(path: &Path) -> Watch {
        let mut w = Watch::memory();
        w.path = Some(path.to_path_buf());
        match std::fs::read_to_string(path) {
            Ok(s) => match json::parse(&s) {
                Ok(Value::Obj(entries)) => {
                    let mut g = w.lock();
                    for (id, v) in entries {
                        if matches!(v, Value::Obj(_)) {
                            if let Some(Value::Obj(entries)) = v.get("sequences") {
                                let recent = entries
                                    .iter()
                                    .take(RECENT_SESSIONS)
                                    .filter_map(|(session, value)| match value {
                                        Value::Num(n) => Some((session.clone(), *n as i64)),
                                        _ => None,
                                    })
                                    .collect();
                                g.sequences.insert(id.clone(), recent);
                            }
                            g.m.insert(id, WState::from_json(&v));
                        } else {
                            g.dirty = true; // a null entry: dropped, as Go's repair does
                        }
                    }
                    // Watched with a position was a rewatch left part-way: it's part-way.
                    let mut fixed = false;
                    for s in g.m.values_mut() {
                        if s.watched && s.pos > 0 {
                            s.watched = false;
                            fixed = true;
                        }
                    }
                    g.dirty |= fixed;
                }
                _ => {
                    eprintln!(
                        "core-engine: {} is damaged; progress will not be saved",
                        path.display()
                    );
                    w.readonly = true;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!(
                    "core-engine: {}: {e}; progress will not be saved",
                    path.display()
                );
                w.readonly = true;
            }
        }
        w
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self, id: &str) -> Option<WState> {
        self.lock().m.get(id).copied()
    }

    pub(crate) fn sequences(&self, id: &str) -> Vec<(String, i64)> {
        self.lock().sequences.get(id).cloned().unwrap_or_default()
    }

    /// Every item's state, by id (to bring `watch.json` into the v2 library).
    pub fn entries(&self) -> Vec<(String, WState)> {
        self.lock().m.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    /// A progress view in memory holding exactly these states: the v2 library's progress
    /// read through the v1 code (Continue Watching, unseen counts). Never written anywhere.
    pub fn view(states: impl IntoIterator<Item = (String, WState)>) -> Watch {
        let w = Watch::memory();
        {
            let mut g = w.lock();
            for (id, s) in states {
                g.m.insert(id, s);
            }
        }
        w
    }

    /// A position report from the player. Past 90% (or a reported end) counts as watched.
    /// `at` is when it happened, for a report saved offline and sent later (0: now); one
    /// older than what is known is dropped, so a phone coming back online can't undo what was
    /// watched elsewhere since.
    pub fn progress(&self, id: &str, pos: i64, dur: i64, ended: bool, at: f64) -> WState {
        self.report(id, pos, dur, ended, at, None)
    }

    pub fn report(
        &self,
        id: &str,
        pos: i64,
        dur: i64,
        ended: bool,
        at: f64,
        order: Option<(&str, i64)>,
    ) -> WState {
        let out = {
            let mut g = self.lock();
            let pos = pos.max(0);
            let dur = dur.max(0);
            let existing = g.m.get(id).copied().unwrap_or_default();
            if g.disabled {
                return existing;
            }
            if let Some((session, seq)) = order {
                let recent = g.sequences.entry(id.to_owned()).or_default();
                if recent.iter().any(|(s, n)| s == session && *n >= seq) {
                    return existing;
                }
                recent.retain(|(s, _)| s != session);
                recent.insert(0, (session.to_owned(), seq));
                recent.truncate(RECENT_SESSIONS);
                g.dirty = true;
            }
            if at > 0.0 && at < existing.at {
                return existing;
            }
            let next_dur = existing.dur.max(dur);
            let past_90 = next_dur > 0 && (pos as i128) * 10 >= (next_dur as i128) * 9;
            if !ended && !past_90 && pos < 20_000 && existing.pos == 0 {
                // Opened and closed straight away: stays off Continue Watching without polluting watch.json.
                return existing;
            }
            let s = g.m.entry(id.to_string()).or_default();
            let at = if at <= 0.0 { now() } else { at };
            s.dur = next_dur;
            if ended || past_90 {
                if !s.watched {
                    s.plays += 1; // once per viewing
                }
                (s.watched, s.pos, s.at) = (true, 0, at);
            } else {
                (s.watched, s.pos, s.at) = (false, pos, at);
            }
            let out = *s;
            debug_assert!(
                !(out.watched && out.pos > 0),
                "watch state cannot be both finished and part-way"
            );
            g.dirty = true;
            out
        };
        if out.watched {
            self.flush();
        }
        out
    }

    /// Permanently disables disk writes for a deleted profile so in-flight flushes cannot resurrect its file.
    pub fn invalidate(&self) {
        let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        g.m.clear();
        g.sequences.clear();
        g.dirty = false;
        g.disabled = true;
    }

    /// Marks items watched or not, by hand.
    pub fn set_watched(&self, ids: &[&str], watched: bool) {
        {
            let mut g = self.lock();
            let t = now();
            for id in ids {
                let s = g.m.entry(id.to_string()).or_default();
                if watched && !s.watched {
                    s.plays += 1;
                }
                (s.watched, s.pos, s.at) = (watched, 0, t);
            }
            g.dirty = true;
        }
        self.flush();
    }

    /// Writes the record if anything changed, releasing `inner` before disk I/O + `fsync`.
    pub fn flush(&self) {
        let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
        let Some(path) = &self.path else {
            self.lock().dirty = false;
            return;
        };
        let data = {
            let mut g = self.lock();
            if !g.dirty || self.readonly || g.disabled {
                return;
            }
            let mut v = Value::obj();
            for (id, s) in &g.m {
                let mut record = s.to_json();
                if let Some(recent) = g.sequences.get(id) {
                    let mut sequences = Value::obj();
                    for (session, seq) in recent {
                        sequences.push(session, *seq);
                    }
                    record.push("sequences", sequences);
                }
                v.push(id, record);
            }
            g.dirty = false;
            v.to_json().into_bytes()
        };
        match write_atomic(path, &data) {
            Ok(()) => {
                self.lock().written = Instant::now();
            }
            Err(e) => {
                eprintln!("core-engine: saving {}: {e}", path.display());
                let mut g = self.lock();
                if !g.disabled {
                    g.dirty = true;
                }
            }
        }
    }

    /// Writes the record if it changed and the last write was long enough ago.
    pub fn flush_if_due(&self) {
        let due = {
            let g = self.lock();
            g.dirty && g.written.elapsed() >= FLUSH_EVERY
        };
        if due {
            self.flush();
        }
    }

    /// Where you left off in these episodes, and when: the one played last if it's part-way,
    /// else the next one not seen yet.
    pub fn carry_on(&self, cat: &Catalog, eps: &[usize]) -> Option<(usize, f64)> {
        let g = self.lock();
        let get = |i: usize| g.m.get(&cat.item(i).id);
        let mut last = (0.0, None::<(usize, WState)>);
        for (n, &e) in eps.iter().enumerate() {
            if let Some(s) = get(e) {
                if (s.watched || s.pos > 0) && s.at >= last.0 {
                    last = (s.at, Some((n, *s)));
                }
            }
        }
        let (at, (n, s)) = (last.0, last.1?);
        if s.pos > 0 {
            return Some((eps[n], at));
        }
        eps[n + 1..]
            .iter()
            .find(|&&e| get(e).is_none_or(|s| !s.watched))
            .map(|&e| (e, at))
    }

    /// Continue Watching: films part-way through, and where you are in each show you're
    /// working through (dropped after four months untouched), newest activity first.
    pub fn continue_row(&self, cat: &Catalog) -> Vec<usize> {
        let mut out: Vec<(usize, f64)> = Vec::new();
        for &m in &cat.movies {
            if let Some(s) = self.get(&cat.item(m).id).filter(WState::part_way) {
                out.push((m, s.at));
            }
        }
        let t = now();
        for &sh in &cat.shows {
            if let Some((ep, last)) = self.carry_on(cat, &cat.episodes_of(sh)) {
                if t - last <= 120.0 * 86400.0 {
                    out.push((ep, last));
                }
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.into_iter().map(|e| e.0).collect()
    }
}

/// Writes `path` whole or not at all: a temporary file beside it, readable only by this user,
/// then a rename over it.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_restores_dirty_flag_on_write_failure() {
        let dir = std::env::temp_dir().join(format!("watch-dirty-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Put a regular file at `blocker` so `blocker/watch.json` cannot be created.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let w = Watch::load(&blocker.join("watch.json"));
        // Note: `load` fails to open under non-dir parent only if read_to_string gives NotFound or ENOTDIR;
        // construct a writable Watch pointing at an unwritable target directly to test flush failure.
        let mut w2 = Watch::memory();
        w2.path = Some(blocker.join("watch.json"));
        w2.progress("item1", 60_000, 120_000, false, 100.0);
        assert!(w2.lock().dirty);
        w2.flush();
        assert!(
            w2.lock().dirty,
            "dirty flag must be restored when write_atomic fails"
        );
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
