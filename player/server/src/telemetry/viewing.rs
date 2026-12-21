//! Opt-in per-profile viewing intervals, events, track choices, browsing counts, and heatmaps.

use super::{IDLE, MAX_TRACKS};
use crate::json::Value;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::time::Instant;

#[derive(Clone, Debug, PartialEq)]
pub struct ViewEvent {
    pub kind: &'static str,
    pub pos_ms: i64,
    pub to_ms: i64,
}

#[derive(Clone, Debug)]
pub(super) struct Track {
    pub(super) profile: String,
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
    pub(super) tracks: HashMap<String, Track>,
    /// Where each (profile, title) last stopped, to see a resume.
    pub(super) stopped: HashMap<(String, String), i64>,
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

/// Sound and subtitle choices: per kind and value, how often the viewer picked it and how
/// often the player did.
pub(super) fn choices(c: &Connection, profile: &str) -> Value {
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
pub(super) fn browsing(c: &Connection, profile: &str) -> Value {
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
pub(super) fn heatmap(c: &Connection, profile: &str, title: &str) -> Value {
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
