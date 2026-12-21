//! Playback health rollups, version regression comparison, and alert generation.

use crate::json::Value;
use rusqlite::Connection;

pub(super) struct HealthRow {
    pub(super) day: i64,
    pub(super) version: String,
    pub(super) platform: String,
    pub(super) source: String,
    pub(super) outcome: String,
    startup_ms: Option<i64>,
    stall_ms: i64,
    stalls: i64,
    seek_ms: Option<i64>,
    played_ms: Option<i64>,
    open_ms: Option<i64>,
    pub(super) engine_version: String,
    network_rate: Option<i64>,
    buffer_ahead_ms: Option<i64>,
    frames_shown: Option<i64>,
    frames_dropped: Option<i64>,
    upstream_first_byte_ms: Option<i64>,
    upstream_fallbacks: Option<i64>,
}

pub(super) fn health_rows(c: &Connection) -> Vec<HealthRow> {
    c.prepare(
        "SELECT app_version, platform, source, outcome, startup_ms, stalls, stall_ms, seek_ms,
         played_ms, open_ms, day, engine_version, network_rate,
         buffer_ahead_ms, frames_shown, frames_dropped, upstream_first_byte_ms,
         upstream_fallbacks FROM attempts",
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
                engine_version: s(11)?,
                network_rate: r.get(12)?,
                buffer_ahead_ms: r.get(13)?,
                frames_shown: r.get(14)?,
                frames_dropped: r.get(15)?,
                upstream_first_byte_ms: r.get(16)?,
                upstream_fallbacks: r.get(17)?,
            })
        })?
        .collect()
    })
    .unwrap_or_default()
}

/// One version, platform and source's numbers.
#[derive(Debug, Default, PartialEq)]
pub(super) struct GroupStats {
    attempts: usize,
    outcomes: Vec<(String, usize)>,
    starts: Vec<i64>,
    seeks: Vec<i64>,
    opens: Vec<i64>,
    stalls: i64,
    stall_ms: i64,
    played_ms: i64,
    rates: Vec<i64>,
    buffers: Vec<i64>,
    /// Frames shown and dropped, over attempts that reported both.
    frames: (i64, i64),
    engines: Vec<(String, usize)>,
    /// Cloud origin waits for headers, and attempts that gave up an open-ended request,
    /// over attempts whose upstream figures are known.
    first_bytes: Vec<i64>,
    fallbacks: Option<i64>,
}

impl GroupStats {
    pub(super) fn of(rs: &[&HealthRow]) -> GroupStats {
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
            rates: sorted(&|r| r.network_rate),
            buffers: sorted(&|r| r.buffer_ahead_ms),
            frames: rs
                .iter()
                .filter_map(|r| Some((r.frames_shown?, r.frames_dropped?)))
                .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1)),
            first_bytes: sorted(&|r| r.upstream_first_byte_ms),
            fallbacks: rs
                .iter()
                .filter_map(|r| r.upstream_fallbacks)
                .map(|n| (n > 0) as i64)
                .reduce(|a, b| a + b),
            engines: {
                let mut e: std::collections::BTreeMap<&str, usize> = Default::default();
                for r in rs {
                    *e.entry(r.engine_version.as_str()).or_default() += 1;
                }
                e.into_iter().map(|(k, n)| (k.to_string(), n)).collect()
            },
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

    pub(super) fn to_json(&self, ver: &str, plat: &str, src: &str) -> Value {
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
            ("buffer_ahead", &self.buffers),
            ("upstream_first_byte", &self.first_bytes),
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
        if !self.rates.is_empty() {
            g.push("network_rate_p10", pct(&self.rates, 10));
            g.push("network_rate_p50", pct(&self.rates, 50));
        }
        if let Some(n) = self.fallbacks {
            g.push("upstream_fallback_attempts", n);
        }
        let (shown, dropped) = self.frames;
        if shown + dropped > 0 {
            let r = dropped as f64 / (shown + dropped) as f64;
            g.push("dropped_frame_ratio", (r * 10_000.0).round() / 10_000.0);
        }
        // Rows from before the engine version was kept show as "unknown".
        let mut e = Value::obj();
        for (v, n) in &self.engines {
            e.push(if v.is_empty() { "unknown" } else { v }, *n as i64);
        }
        g.push("engine_versions", e);
        g
    }
}

/// Fewest recent attempts on a platform before its failure share can raise an alert.
pub const ALERT_MIN: usize = 10;

/// Problems worth a line at the top of System: many recent plays on one platform failing to
/// start (a fifth or more of at least `ALERT_MIN` in two days), a version flagged worse, or
/// telemetry rows dropped. Each says what it saw, not why.
pub(super) fn alerts(
    rows: &[HealthRow],
    regs: &Value,
    dropped: u64,
    failed: u64,
    today: i64,
) -> Value {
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
    if failed > 0 {
        out.push(alert(
            "err",
            format!("{failed} telemetry rows not saved (the database refused them)"),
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
pub(super) fn regressions(stats: &[(String, String, String, GroupStats)]) -> Value {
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

pub(super) fn pct(sorted: &[i64], p: usize) -> i64 {
    let i = ((sorted.len() - 1) * p + 50) / 100;
    sorted[i.min(sorted.len() - 1)]
}
